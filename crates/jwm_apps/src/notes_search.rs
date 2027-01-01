//! Persistent FTS5 candidates with source reconciliation and opened-path witnesses.
use super::{MAX_TEXT_BYTES, read_limited};
use crate::notes_scope::{NotebookScope, descriptor_path};
use jwm_content_core::FileVersion;
use jwm_knowledge::markdown::{tags, valid_tag};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

fn query_text(query: &str) -> Option<&str> {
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

// A literal occurrence of an ASCII lowercase needle survives Unicode
// lowercasing of the whole haystack (ASCII lowercase, digits and punctuation
// never change). A bounded mixed-script path also avoids Unicode folding
// when no non-ASCII lowercase mapping can introduce a needle byte.
fn contains_folded_literal(text: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.is_ascii() && !needle.bytes().any(|byte| byte.is_ascii_uppercase()) {
        if text.contains(needle) {
            return true;
        }
        // Unicode lowercasing cannot introduce a non-letter ASCII byte
        // or remove the scalar between two such bytes. Numeric and
        // punctuation-only literals are therefore fully decided above.
        if !needle.bytes().any(|byte| byte.is_ascii_lowercase()) {
            return false;
        }
        // A one-byte lowercase ASCII letter can be introduced only by
        // its ASCII uppercase counterpart or one of the two Unicode
        // mappings below. No whole-note allocation is needed, including
        // when the first typed character has no matching note.
        if needle.len() == 1 {
            let letter = char::from(needle.as_bytes()[0]);
            return text.contains(letter.to_ascii_uppercase())
                || (letter == 'k' && text.contains('K'))
                || (letter == 'i' && text.contains('İ'));
        }
        // A case-insensitive ASCII match in an ASCII window is also a
        // positive proof for whole-string Unicode lowercasing. Check only a
        // bounded prefix of long mixed-script notes (typically the heading).
        // If that check misses, the guarded ASCII path below can still
        // decide the full text without changing the Unicode fallback.
        if text.len() >= 1024 && needle.len() <= 64 {
            let prefix = &text.as_bytes()[..256];
            // A Markdown title or front matter may occupy the first 256
            // ASCII bytes even when the body is mixed-script. Inspect one
            // bounded KiB for admission, but keep the cheap positive proof
            // and the full-text fallback exactly as before.
            if !text.as_bytes()[..1024].is_ascii() {
                if prefix
                    .windows(needle.len())
                    .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
                {
                    return true;
                }
                // For an ASCII lowercase needle, non-ASCII UTF-8 bytes
                // separate potential matches. The only non-ASCII Unicode
                // lower mappings that can introduce ASCII are Kelvin sign
                // (k) and dotted capital I (i + combining dot). If either
                // can affect this needle, project those exact mappings.
                // Contextual Greek sigma stays non-ASCII. The exhaustive
                // scalar test below guards this against Unicode upgrades.
                let kelvin = needle.contains('k') && text.contains('K');
                let dotted = needle.contains('i') && text.contains('İ');
                if !kelvin && !dotted {
                    return text.to_ascii_lowercase().contains(needle);
                }
                // For an ASCII needle, the other non-ASCII characters
                // remain separators under Unicode lowercasing. Only these
                // two mappings can contribute an ASCII byte. Preserve the
                // combining dot after İ, and remove the Kelvin sign's
                // multibyte encoding so an ASCII match can cross it.
                let mut projected = String::with_capacity(text.len());
                let mut start = 0;
                let mut density_start = 0;
                let mut density_count = 0;
                let mut kelvins = text.match_indices('K').peekable();
                let mut dotted_is = text.match_indices('İ').peekable();
                loop {
                    let next = match (kelvins.peek(), dotted_is.peek()) {
                        (Some((k, _)), Some((i, _))) if k < i => kelvins.next(),
                        (_, Some(_)) => dotted_is.next(),
                        (Some(_), None) => kelvins.next(),
                        (None, None) => break,
                    };
                    let (offset, special) = next.expect("a matching character was observed");
                    // A highly concentrated run of mapping characters
                    // favors the standard Unicode implementation. Stop
                    // projecting before copying an entire dense run.
                    if offset - density_start >= 4096 {
                        density_start = offset;
                        density_count = 0;
                    }
                    density_count += 1;
                    if density_count > 512 {
                        return text.to_lowercase().contains(needle);
                    }
                    projected.push_str(&text[start..offset]);
                    projected.push_str(if special == "K" { "k" } else { "i\u{307}" });
                    start = offset + special.len();
                }
                projected.push_str(&text[start..]);
                projected.make_ascii_lowercase();
                return projected.contains(needle);
            }
        }
    }
    text.to_lowercase().contains(needle)
}

#[cfg(test)]
thread_local! {
    static TAG_LITERAL_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static TAG_LETTER_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn matches_query(text: &str, query: &str) -> bool {
    let Some(remainder) = query_text(query) else {
        return false;
    };
    let mut filters = query;
    // A case-free ASCII literal can be decided by one substring search.
    // On long tagged notes, reject this cheap miss before parsing Markdown
    // fences, comments, front matter and inline tags. For other literals
    // retain the established tag-first order and Unicode case semantics.
    let literal_first = filters != remainder
        && text.len() >= 1024
        && !remainder.is_empty()
        && remainder.len() <= 64
        && remainder.is_ascii()
        && !remainder.bytes().any(|byte| byte.is_ascii_alphabetic());
    #[cfg(test)]
    let literal_first = literal_first && TAG_LITERAL_FIRST.get();
    if literal_first && !text.contains(remainder) {
        return false;
    }
    // A single lowercase ASCII letter has an exact allocation-free
    // predicate above, including Kelvin sign and dotted I. Reject its
    // miss before parsing a long tagged Markdown note; a positive still
    // requires every tag. Two-character and longer letters keep the
    // established tag-first folding policy.
    let letter_first = filters != remainder
        && text.len() >= 1024
        && remainder.len() == 1
        && remainder.as_bytes()[0].is_ascii_lowercase();
    #[cfg(test)]
    let letter_first = letter_first && TAG_LETTER_FIRST.get();
    if letter_first && !contains_folded_literal(text, remainder) {
        return false;
    }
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
    literal_first || letter_first || contains_folded_literal(text, remainder)
}

const APPLICATION_ID: i64 = 0x4a574e53;
const PREVIEW_ORDER_DDL: &str =
    "CREATE INDEX notes_preview_order ON documents(modified DESC,nanos DESC,path)";
const PREVIEW_ORDER_QUERY: &str = "SELECT sql FROM sqlite_master WHERE type='index' AND name='notes_preview_order' AND tbl_name='documents'";
static PREVIEW_ORDER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn preview_order_available(connection: &Connection) -> Result<bool, String> {
    let definition: Option<String> = connection
        .query_row(PREVIEW_ORDER_QUERY, [], |row| row.get(0))
        .optional()
        .map_err(|error| error.to_string())?;
    Ok(definition.as_deref() == Some(PREVIEW_ORDER_DDL))
}
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS scope(root BLOB NOT NULL, device TEXT NOT NULL, inode TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS documents(id INTEGER PRIMARY KEY,path BLOB UNIQUE NOT NULL,stamp TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,normalized TEXT NOT NULL,modified INTEGER NOT NULL,nanos INTEGER NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS document_search USING fts5(normalized,content=documents,content_rowid=id,tokenize='trigram');
CREATE TRIGGER IF NOT EXISTS document_insert AFTER INSERT ON documents BEGIN
 INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END;
CREATE TRIGGER IF NOT EXISTS document_delete AFTER DELETE ON documents BEGIN
 INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized); END;
CREATE TRIGGER IF NOT EXISTS document_update AFTER UPDATE ON documents BEGIN
 INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized);
 INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END;";

// SQLite stores the CREATE statement without IF NOT EXISTS or its final
// semicolon. Only replace the exact legacy trigger owned by this schema.
// Metadata and original-case/title updates still update documents, while
// the external-content FTS index needs writes only when normalized changes.
const LEGACY_UPDATE_TRIGGER: &str = "CREATE TRIGGER document_update AFTER UPDATE ON documents BEGIN
 INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized);
 INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END";
const UPDATE_TRIGGER: &str = "CREATE TRIGGER document_update AFTER UPDATE ON documents WHEN old.id IS NOT new.id OR old.normalized IS NOT new.normalized BEGIN
 INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized);
 INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END";

fn upgrade_document_update_trigger(connection: &Connection) -> Result<(), String> {
    let definition: Option<String> = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='trigger' AND name='document_update' AND tbl_name='documents'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if definition.as_deref() == Some(LEGACY_UPDATE_TRIGGER) {
        // The calling reconciliation transaction owns migration and data
        // changes together. Cancellation/rollback restores the legacy schema.
        connection
            .execute_batch("DROP TRIGGER document_update")
            .map_err(|error| error.to_string())?;
        connection
            .execute_batch(UPDATE_TRIGGER)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

// The phase experiment is intentionally test-only. Ordinary Notes binaries
// contain neither the sampling state nor the additional clock reads.
#[cfg(test)]
thread_local! {
    static PROFILE_INDEXED_SCAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
#[derive(Default)]
struct ScanPhases {
    setup: Duration,
    reconcile: Duration,
    query: Duration,
    commit: Duration,
    validation_attempts: usize,
    validation_samples: usize,
    validation_sample_time: Duration,
}

#[cfg(test)]
fn phase_start(enabled: bool) -> Option<Instant> {
    enabled.then(Instant::now)
}

#[cfg(test)]
fn phase_elapsed(start: Option<Instant>) -> Duration {
    start.map_or(Duration::ZERO, |instant| instant.elapsed())
}

#[derive(Default)]
pub(super) struct Metrics {
    pub observed: usize,
    // Reconciled source sizes choose the sort plan, never match eligibility.
    large_documents: usize,
    pub read_files: usize,
    pub reused: usize,
    pub fts_used: bool,
    pub elapsed_ms: f64,
    #[cfg(test)]
    phases: Option<Box<ScanPhases>>,
}

pub(super) struct Snapshot {
    pub rows: super::NotesRows,
    pub versions: HashMap<PathBuf, FileVersion>,
    pub root_identity: (u64, u64),
    pub index_error: Option<String>,
    pub metrics: Metrics,
}
impl Snapshot {
    fn empty(identity: (u64, u64)) -> Self {
        Self {
            rows: Vec::new(),
            versions: HashMap::new(),
            root_identity: identity,
            index_error: None,
            metrics: Metrics::default(),
        }
    }
    pub fn metrics_json(&self) -> serde_json::Value {
        serde_json::json!({"observed": self.metrics.observed, "read_files": self.metrics.read_files,
            "reused": self.metrics.reused, "fts_used": self.metrics.fts_used,
            "elapsed_ms": self.metrics.elapsed_ms, "matches": self.rows.len(), "fallback": self.index_error})
    }
}

fn stamp(metadata: &fs::Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
}
// Reuse the same serialisation buffer across observed paths. Keep the
// exact stored text representation, including signed timestamps.
fn stamp_into(metadata: &fs::Metadata, buffer: &mut String) {
    use std::fmt::Write;
    buffer.clear();
    write!(
        buffer,
        "{}:{}:{}:{}:{}:{}:{}",
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec()
    )
    .expect("writing to String cannot fail");
}

// SQLite owns the stamp until the row is advanced. Preserve the typed
// String access error for invalid UTF-8 or a non-text cache entry.
fn stamp_matches(row: &rusqlite::Row<'_>, index: usize, version: &str) -> rusqlite::Result<bool> {
    if let Ok(previous) = row.get_ref(index)?.as_str() {
        return Ok(previous == version);
    }
    Ok(row.get::<_, String>(index)? == version)
}

fn directory(root: &Path) -> Result<File, String> {
    directory_with_metadata(root).map(|(file, _)| file)
}
fn directory_with_metadata(root: &Path) -> Result<(File, fs::Metadata), String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(root)
        .map_err(|e| e.to_string())?;
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_dir() {
        return Err("笔记目录不可用。".into());
    }
    Ok((file, metadata))
}
fn check_root(root: &Path, identity: (u64, u64)) -> Result<(), String> {
    let metadata = fs::metadata(root).map_err(|e| e.to_string())?;
    if !metadata.is_dir() || FileVersion::from(&metadata).identity() != identity {
        return Err("笔记目录在搜索期间已被替换，请重试。".into());
    }
    Ok(())
}

/// Open only normal descendants of the selected directory, without following
/// intermediate or final symlinks. Callers retain this descriptor while reading.
pub(super) fn open_member(root: &Path, identity: (u64, u64), path: &Path) -> Result<File, String> {
    #[cfg(test)]
    if DOUBLE_ROOT_STAT_BASELINE.get() {
        return open_member_from(root, identity, path, directory(root)?);
    }
    let (parent, metadata) = directory_with_metadata(root)?;
    open_member_with_root_metadata(root, identity, path, parent, &metadata)
}
#[cfg(test)]
thread_local! {
    static DOUBLE_ROOT_STAT_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn open_scoped_member(scope: &NotebookScope, path: &Path) -> Result<File, String> {
    let path = scope.member_path(path)?;
    let name = path.file_name().ok_or("笔记文件名无效。")?;
    let parent = scope.member_parent(&path)?;
    let pinned = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(descriptor_path(&parent).join(name))
        .map_err(|error| error.to_string())?;
    let metadata = pinned.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("请选择笔记本内的普通文本文件。".into());
    }
    let file = File::open(descriptor_path(&pinned)).map_err(|error| error.to_string())?;
    let current = scope.member_parent(&path)?;
    let named = fs::symlink_metadata(descriptor_path(&current).join(name))
        .map_err(|error| error.to_string())?;
    if !named.is_file()
        || FileVersion::from(&named) != FileVersion::from(&metadata)
        || FileVersion::from(&file.metadata().map_err(|error| error.to_string())?)
            != FileVersion::from(&metadata)
    {
        return Err("笔记路径已更改或被替换。".into());
    }
    Ok(file)
}

#[cfg(test)]
fn open_member_from(
    root: &Path,
    identity: (u64, u64),
    path: &Path,
    parent: File,
) -> Result<File, String> {
    let metadata = parent.metadata().map_err(|e| e.to_string())?;
    open_member_with_root_metadata(root, identity, path, parent, &metadata)
}

// Reuse the kind/identity witness from this fresh directory FD, never a
// prior query's descriptor or pathname metadata. An open FD's device and
// inode cannot change. The opened file and final named-root witnesses
// below still run independently, and callers still recheck the version.
fn open_member_with_root_metadata(
    root: &Path,
    identity: (u64, u64),
    path: &Path,
    parent: File,
    metadata: &fs::Metadata,
) -> Result<File, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "搜索结果超出笔记目录。")?;
    if !metadata.is_dir() || FileVersion::from(metadata).identity() != identity {
        return Err("搜索结果所属目录已被替换。".into());
    }
    // Canonical nested paths can be resolved in one kernel walk. Keep
    // the per-component fallback for older kernels and paths whose spelling
    // Path::components would normalize (or whose length is excessive).
    if let Some(file) = open_nested_member(&parent, relative)? {
        if !file.metadata().map_err(|e| e.to_string())?.is_file() {
            return Err("搜索结果不是普通笔记文件。".into());
        }
        check_root(root, identity)?;
        return Ok(file);
    }
    open_member_components(root, identity, relative, parent)
}

#[cfg(test)]
thread_local! {
    static NESTED_OPEN_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
fn open_nested_member(parent: &File, relative: &Path) -> Result<Option<File>, String> {
    #[cfg(test)]
    if NESTED_OPEN_BASELINE.get() {
        return Ok(None);
    }
    let bytes = relative.as_os_str().as_bytes();
    if bytes.len() > 2048
        || !bytes.contains(&b'/')
        || bytes
            .split(|&b| b == b'/')
            .any(|part| part.is_empty() || part == b"." || part == b".." || part.contains(&0))
    {
        return Ok(None);
    }
    let name = std::ffi::CString::new(bytes).map_err(|_| "无效的笔记路径。")?;
    // Linux open_how ABI: three u64 fields; no creation mode.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK) as u64,
        mode: 0,
        resolve: libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH,
    };
    // SAFETY: the live dirfd, NUL-terminated path and fixed ABI struct
    // outlive the syscall. No creation flag is set.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        // Only lack of syscall support permits the existing component walk.
        // A refusal, symlink, escape, or transient race is not retried.
        if error.raw_os_error() == Some(libc::ENOSYS) {
            return Ok(None);
        }
        return Err(error.to_string());
    }
    // SAFETY: a successful open returns a newly owned descriptor.
    Ok(Some(unsafe {
        <File as std::os::fd::FromRawFd>::from_raw_fd(fd as i32)
    }))
}

fn open_member_components(
    root: &Path,
    identity: (u64, u64),
    relative: &Path,
    mut parent: File,
) -> Result<File, String> {
    let mut parts = relative.components().peekable();
    if parts.peek().is_none() {
        return Err("搜索结果不是普通笔记文件。".into());
    }
    while let Some(component) = parts.next() {
        let Component::Normal(name) = component else {
            return Err("无效的笔记路径。".into());
        };
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if parts.peek().is_none() {
                0
            } else {
                libc::O_DIRECTORY
            };
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| "无效的笔记路径。")?;
        // Resolve exactly one normal component relative to the still-open
        // directory. This avoids allocating a procfs path and resolving its
        // magic link. Nonblocking/no-follow and close-on-exec remain required.
        // SAFETY: the parent FD and NUL-terminated name remain live for the
        // syscall, no creation flag is set, and a successful FD is owned once.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        parent = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
    }
    if !parent.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("搜索结果不是普通笔记文件。".into());
    }
    check_root(root, identity)?;
    Ok(parent)
}

#[cfg(test)]
fn open_member_from_procfs(
    root: &Path,
    identity: (u64, u64),
    path: &Path,
    mut parent: File,
) -> Result<File, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "搜索结果超出笔记目录。")?;
    if FileVersion::from(&parent.metadata().map_err(|e| e.to_string())?).identity() != identity {
        return Err("搜索结果所属目录已被替换。".into());
    }
    let parts: Vec<_> = relative.components().collect();
    for (index, component) in parts.iter().enumerate() {
        let Component::Normal(name) = component else {
            return Err("无效的笔记路径。".into());
        };
        let anchored = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd())).join(name);
        let flags = libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if index + 1 == parts.len() {
                0
            } else {
                libc::O_DIRECTORY
            };
        parent = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(anchored)
            .map_err(|e| e.to_string())?;
    }
    if parts.is_empty() || !parent.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("搜索结果不是普通笔记文件。".into());
    }
    check_root(root, identity)?;
    Ok(parent)
}

#[cfg(test)]
thread_local! {
    static PATH_METADATA_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn walk(
    root: &Path,
    opened: &File,
    depth: usize,
    cancelled: &AtomicBool,
    visit: &mut impl FnMut(&Path, &Path, &File, &std::ffi::OsStr, fs::Metadata) -> Result<(), String>,
) -> Result<(), String> {
    if depth > 16 {
        return Err("笔记子目录超过 16 层。".into());
    }
    let before = FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?);
    let anchored = PathBuf::from(format!("/proc/self/fd/{}", opened.as_raw_fd()));
    let mut path = root.to_path_buf();
    let mut anchored_path = anchored.clone();
    for entry in fs::read_dir(&anchored).map_err(|e| e.to_string())? {
        if cancelled.load(Ordering::Relaxed) {
            return Err("搜索已取消。".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        path.push(&name);
        anchored_path.push(&name);
        // read_dir was opened through our pinned directory descriptor.
        // DirEntry::metadata does not follow symlinks and on Linux GNU uses
        // the iterator's directory FD instead of resolving /proc/self/fd
        // again for every entry. Keep the same anchored path for opens.
        #[cfg(not(test))]
        let metadata = entry.metadata().map_err(|e| e.to_string())?;
        #[cfg(test)]
        let metadata = if PATH_METADATA_BASELINE.get() {
            fs::symlink_metadata(&anchored_path)
        } else {
            entry.metadata()
        }
        .map_err(|e| e.to_string())?;
        if metadata.is_dir() {
            if !name.as_bytes().starts_with(b".") {
                let child = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(&anchored_path)
                    .map_err(|e| e.to_string())?;
                walk(&path, &child, depth + 1, cancelled, visit)?;
            }
        } else if metadata.is_file()
            && metadata.len() <= MAX_TEXT_BYTES
            && path.extension().is_some_and(|extension| {
                ["txt", "md", "markdown"]
                    .iter()
                    .any(|value| extension.eq_ignore_ascii_case(value))
            })
        {
            visit(&path, &anchored_path, opened, &name, metadata)?;
        }
        // Restore the exact raw prefix, including any redundant path separators.
        // PathBuf::pop may normalize a trailing dot or separator.
        path.clear();
        path.push(root);
        anchored_path.clear();
        anchored_path.push(&anchored);
    }
    if FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?) != before {
        return Err("笔记目录在搜索期间发生变化，请重试。".into());
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static PROCFS_NOTE_READ_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn open_walk_note(
    parent: &File,
    name: &std::ffi::OsStr,
    _anchored: &Path,
) -> std::io::Result<File> {
    #[cfg(test)]
    if PROCFS_NOTE_READ_BASELINE.get() {
        return OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(_anchored);
    }
    // The name comes from the directory iterator opened through this pinned
    // descriptor. Resolve that same one component without a second procfs
    // magic-link walk. Keep the original no-follow, nonblocking and CLOEXEC
    // flags; read_note still verifies the exact version before and after I/O.
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(part)) if part == name)
        || components.next().is_some()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid note name",
        ));
    }
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid note name"))?;
    // SAFETY: parent and C string are live, no creation flag is used, and
    // ownership of the returned descriptor is transferred exactly once.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) })
    }
}

fn read_note(
    parent: &File,
    name: &std::ffi::OsStr,
    anchored: &Path,
    expected: &fs::Metadata,
) -> Result<Option<String>, String> {
    let file = match open_walk_note(parent, name, anchored) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || FileVersion::from(&metadata) != FileVersion::from(expected) {
        return Err("笔记在搜索期间已被替换。".into());
    }
    let content = read_limited(&file)?;
    if FileVersion::from(&file.metadata().map_err(|e| e.to_string())?)
        != FileVersion::from(expected)
    {
        return Err("笔记在读取期间已被修改。".into());
    }
    Ok(String::from_utf8(content).ok())
}

pub(super) fn direct(root: &Path, query: &str, cancelled: &AtomicBool) -> Result<Snapshot, String> {
    direct_in(root, None, query, cancelled)
}

pub(super) fn direct_in(
    root: &Path,
    scope: Option<&NotebookScope>,
    query: &str,
    cancelled: &AtomicBool,
) -> Result<Snapshot, String> {
    let started = Instant::now();
    let opened = scope.map_or_else(|| directory(root), NotebookScope::directory)?;
    let identity = FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?).identity();
    let mut snapshot = Snapshot::empty(identity);
    let mut rows = Vec::new();
    walk(
        root,
        &opened,
        0,
        cancelled,
        &mut |path, anchored, parent, name, metadata| {
            snapshot.metrics.observed += 1;
            snapshot.metrics.read_files += 1;
            if let Some(body) = read_note(parent, name, anchored, &metadata)?
                && matches_query(&body, query)
            {
                snapshot
                    .versions
                    .insert(path.to_path_buf(), FileVersion::from(&metadata));
                rows.push((
                    path.to_path_buf(),
                    crate::note_title(&body),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                ));
            }
            Ok(())
        },
    )?;
    check_root(root, identity)?;
    rows.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.0.cmp(&b.0))
    });
    snapshot.rows = rows
        .into_iter()
        .filter_map(|(path, title, _, _)| {
            let opened = open_member(root, identity, &path).ok()?;
            let current = FileVersion::from(&opened.metadata().ok()?);
            (snapshot.versions.get(&path) == Some(&current)).then_some((path, title))
        })
        .collect();
    snapshot.metrics.elapsed_ms = started.elapsed().as_secs_f64() * 1000.;
    if let Some(scope) = scope {
        scope.verify()?;
    }
    Ok(snapshot)
}

pub(super) fn cache_path(root: &Path, cache: &Path) -> PathBuf {
    cache.join(format!(
        "fts-v1-{:x}.sqlite3",
        Sha256::digest(root.as_os_str().as_bytes())
    ))
}

const OBSERVED_ID_DDL: &str = "CREATE TEMP TABLE observed(id INTEGER PRIMARY KEY);";

// A bounded private bitmap can record the exact integer IDs already
// returned by the path lookup, without inserting every existing note into
// a temporary B-tree. New IDs outside the initial extent still use the
// original table. Holes are allowed: a missing bit names a possible prior
// row, never proof that the row exists.
struct ObservedExtent {
    first: i64,
    len: usize,
    seen: usize,
    words: Vec<u64>,
}

impl ObservedExtent {
    fn new(first: i64, last: i64) -> Option<Self> {
        let len = usize::try_from(last.checked_sub(first)?.checked_add(1)?).ok()?;
        if !(4096..=1_250_000).contains(&len) {
            return None;
        }
        let mut words = Vec::new();
        words.try_reserve_exact(len.div_ceil(64)).ok()?;
        words.resize(len.div_ceil(64), 0);
        Some(Self {
            first,
            len,
            seen: 0,
            words,
        })
    }

    fn offset(&self, id: i64) -> Option<usize> {
        let offset = usize::try_from(id.checked_sub(self.first)?).ok()?;
        (offset < self.len).then_some(offset)
    }

    fn record(&mut self, id: i64) -> Option<bool> {
        let offset = self.offset(id)?;
        let mask = 1 << (offset % 64);
        let word = &mut self.words[offset / 64];
        if *word & mask != 0 {
            return Some(false);
        }
        *word |= mask;
        self.seen += 1;
        Some(true)
    }

    fn ids(&self, present: bool) -> impl Iterator<Item = i64> + '_ {
        self.words
            .iter()
            .enumerate()
            .flat_map(move |(index, &word)| {
                let base = index * 64;
                let valid = self.len.saturating_sub(base).min(64);
                let mask = u64::MAX >> (64 - valid);
                let mut bits = (if present { word } else { !word }) & mask;
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    Some(self.first + (base + bit) as i64)
                })
            })
    }
}

#[cfg(test)]
thread_local! {
    static OBSERVED_BITMAP_BASELINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static OBSERVED_BITMAP_DECISION: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

// Unknown local-cache schema/trigger definitions retain the prior path-based
// behavior. In particular RETURNING reports values before AFTER triggers,
// so an unexpected trigger must never invalidate an observed primary key.
fn observed_id_layout_available(connection: &Connection) -> Result<bool, String> {
    let mut statement = connection
        .prepare("SELECT name,sql FROM sqlite_master WHERE name IN('documents','document_search') OR type='trigger' ORDER BY name")
        .map_err(|e| e.to_string())?;
    let expected = [
        (
            "document_delete",
            "CREATE TRIGGER document_delete AFTER DELETE ON documents BEGIN\n INSERT INTO document_search(document_search,rowid,normalized) VALUES('delete',old.id,old.normalized); END",
        ),
        (
            "document_insert",
            "CREATE TRIGGER document_insert AFTER INSERT ON documents BEGIN\n INSERT INTO document_search(rowid,normalized) VALUES(new.id,new.normalized); END",
        ),
        (
            "document_search",
            "CREATE VIRTUAL TABLE document_search USING fts5(normalized,content=documents,content_rowid=id,tokenize='trigram')",
        ),
        ("document_update", UPDATE_TRIGGER),
        (
            "documents",
            "CREATE TABLE documents(id INTEGER PRIMARY KEY,path BLOB UNIQUE NOT NULL,stamp TEXT NOT NULL,title TEXT NOT NULL,body TEXT NOT NULL,normalized TEXT NOT NULL,modified INTEGER NOT NULL,nanos INTEGER NOT NULL)",
        ),
    ];
    let mut rows = statement.query([]).map_err(|e| e.to_string())?;
    for (expected_name, expected_sql) in expected {
        let Some(row) = rows.next().map_err(|e| e.to_string())? else {
            return Ok(false);
        };
        if row.get::<_, String>(0).map_err(|e| e.to_string())? != expected_name
            || row
                .get::<_, Option<String>>(1)
                .map_err(|e| e.to_string())?
                .as_deref()
                != Some(expected_sql)
        {
            return Ok(false);
        }
    }
    Ok(rows.next().map_err(|e| e.to_string())?.is_none())
}

fn indexed(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    query: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<Snapshot, String> {
    indexed_with_observed_layout(
        root,
        explicit_scope,
        cache,
        query,
        cancelled,
        OBSERVED_ID_DDL,
    )
}

fn indexed_with_observed_layout(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    query: &str,
    cancelled: Arc<AtomicBool>,
    observed_ddl: &str,
) -> Result<Snapshot, String> {
    indexed_with_update_policy(
        root,
        explicit_scope,
        cache,
        query,
        cancelled,
        observed_ddl,
        true,
    )
}

fn indexed_with_update_policy(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    query: &str,
    cancelled: Arc<AtomicBool>,
    observed_ddl: &str,
    skip_redundant_fts: bool,
) -> Result<Snapshot, String> {
    let started = Instant::now();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(cache)
        .map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(cache).map_err(|e| e.to_string())?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("全文索引缓存目录必须由当前用户私有持有。".into());
    }
    let path = cache_path(root, cache);
    let owned = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| e.to_string())?;
    let metadata = owned.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err("全文索引缓存不是私有普通文件。".into());
    }
    let mut connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|e| e.to_string())?;
    connection
        .busy_timeout(Duration::from_millis(500))
        .map_err(|e| e.to_string())?;
    let marker: i64 = connection
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    let tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if marker != APPLICATION_ID && !(marker == 0 && tables == 0) {
        return Err("已有缓存缺少 Notes 索引身份，已保留。".into());
    }
    connection.execute_batch("PRAGMA cache_size=-8192; PRAGMA temp_store=FILE; PRAGMA max_page_count=262144; PRAGMA journal_mode=WAL;").map_err(|e| e.to_string())?;
    let interrupt = cancelled.clone();
    connection
        .progress_handler(1000, Some(move || interrupt.load(Ordering::Relaxed)))
        .map_err(|e| e.to_string())?;
    let opened = explicit_scope.map_or_else(|| directory(root), NotebookScope::directory)?;
    let identity = FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?).identity();
    let mut snapshot = Snapshot::empty(identity);
    #[cfg(test)]
    if PROFILE_INDEXED_SCAN.get() {
        snapshot.metrics.phases = Some(Box::default());
    }
    let transaction = connection.transaction().map_err(|e| e.to_string())?;
    let schema_version: i64 = transaction
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    if schema_version > 1 {
        return Err("全文索引缓存来自更新版本，已保留。".into());
    }
    let objects: i64 = transaction.query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN('scope','documents','document_search','document_insert','document_delete','document_update')", [], |row| row.get(0)).map_err(|e| e.to_string())?;
    let definition: Option<String> = transaction
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='document_search'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let trigram = definition
        .as_ref()
        .is_some_and(|definition| definition.contains("tokenize='trigram'"));
    if marker != APPLICATION_ID || schema_version != 1 || objects != 6 || !trigram {
        if definition.is_some() && !trigram {
            transaction
                .execute_batch("DROP TABLE document_search")
                .map_err(|e| e.to_string())?;
        }
        transaction
            .execute_batch(SCHEMA)
            .map_err(|e| e.to_string())?;
        transaction
            .pragma_update(None, "application_id", APPLICATION_ID)
            .map_err(|e| e.to_string())?;
        transaction
            .pragma_update(None, "user_version", 1)
            .map_err(|e| e.to_string())?;
        transaction
            .execute(
                "INSERT INTO document_search(document_search) VALUES('rebuild')",
                [],
            )
            .map_err(|e| e.to_string())?;
    }
    if skip_redundant_fts {
        upgrade_document_update_trigger(&transaction)?;
    }
    let scope: Option<(Vec<u8>, String, String)> = transaction
        .query_row("SELECT root,device,inode FROM scope LIMIT 1", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(|e| e.to_string())?;
    let current_scope = (
        root.as_os_str().as_bytes().to_vec(),
        identity.0.to_string(),
        identity.1.to_string(),
    );
    if scope.as_ref() != Some(&current_scope) {
        transaction
            .execute_batch("DELETE FROM documents; DELETE FROM scope;")
            .map_err(|e| e.to_string())?;
        transaction
            .execute(
                "INSERT INTO scope VALUES(?1,?2,?3)",
                params![current_scope.0, current_scope.1, current_scope.2],
            )
            .map_err(|e| e.to_string())?;
    }
    let observed_ids =
        observed_ddl == OBSERVED_ID_DDL && observed_id_layout_available(&transaction)?;
    let observed_ddl = if observed_ddl == OBSERVED_ID_DDL && !observed_ids {
        "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;"
    } else {
        observed_ddl
    };
    transaction
        .execute_batch(observed_ddl)
        .map_err(|e| e.to_string())?;
    let bitmap_enabled = observed_ids;
    #[cfg(test)]
    let bitmap_enabled = bitmap_enabled && !OBSERVED_BITMAP_BASELINE.get();
    let mut extent = if bitmap_enabled {
        let (first, last): (Option<i64>, Option<i64>) = transaction
            .query_row(
                "SELECT (SELECT min(id) FROM documents),(SELECT max(id) FROM documents)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        first
            .zip(last)
            .and_then(|(first, last)| ObservedExtent::new(first, last))
    } else {
        None
    };

    // On a private reconciliation transaction the exact unique path lookup
    // already identifies the document row. Retain its integer primary key
    // rather than duplicating every potentially long path in a TEMP B-tree.
    // The legacy path layouts remain available for exact comparison tests.
    let mut lookup = transaction
        .prepare(if observed_ids {
            "SELECT stamp,id FROM documents WHERE path=?1"
        } else {
            "SELECT stamp FROM documents WHERE path=?1"
        })
        .map_err(|e| e.to_string())?;
    let upsert_sql = "INSERT INTO documents(path,stamp,title,body,normalized,modified,nanos) VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(path) DO UPDATE SET stamp=excluded.stamp,title=excluded.title,body=excluded.body,normalized=excluded.normalized,modified=excluded.modified,nanos=excluded.nanos";
    let returning_sql = format!("{upsert_sql} RETURNING id");
    let mut upsert = transaction
        .prepare(if observed_ids {
            &returning_sql
        } else {
            upsert_sql
        })
        .map_err(|e| e.to_string())?;
    let mut version = String::with_capacity(128);
    let mut observed = transaction
        .prepare("INSERT INTO observed VALUES(?1)")
        .map_err(|e| e.to_string())?;
    #[cfg(test)]
    let reconcile_started = phase_start(snapshot.metrics.phases.is_some());
    #[cfg(test)]
    if let Some(phases) = &mut snapshot.metrics.phases {
        phases.setup = reconcile_started
            .expect("enabled phase")
            .duration_since(started);
    }
    walk(
        root,
        &opened,
        0,
        &cancelled,
        &mut |path, anchored, parent, name, metadata| {
            snapshot.metrics.observed += 1;
            let path_bytes = path.as_os_str().as_bytes();
            stamp_into(&metadata, &mut version);
            let prior = lookup
                .query_row([path_bytes], |row| {
                    let unchanged = stamp_matches(row, 0, &version)?;
                    let id = if observed_ids {
                        Some(row.get::<_, i64>(1)?)
                    } else {
                        None
                    };
                    Ok((unchanged, id))
                })
                .optional()
                .map_err(|e| e.to_string())?;
            let id = if let Some((true, id)) = prior {
                snapshot.metrics.reused += 1;
                id
            } else {
                snapshot.metrics.read_files += 1;
                let Some(body) = read_note(parent, name, anchored, &metadata)? else {
                    return Ok(());
                };
                let title = crate::note_title(&body);
                let normalized = body.to_lowercase();
                let modified = metadata.mtime();
                let nanos = metadata.mtime_nsec();
                let bindings = params![
                    path_bytes, version, title, body, normalized, modified, nanos
                ];
                if observed_ids {
                    Some(
                        upsert
                            .query_row(bindings, |row| row.get::<_, i64>(0))
                            .map_err(|e| e.to_string())?,
                    )
                } else {
                    upsert.execute(bindings).map_err(|e| e.to_string())?;
                    None
                }
            };
            if metadata.len() >= 4096 {
                snapshot.metrics.large_documents += 1;
            }
            if observed_ids {
                let id = id.ok_or("Observed document has no primary key")?;
                match extent.as_mut().and_then(|extent| extent.record(id)) {
                    Some(true) => {}
                    Some(false) => {
                        // Preserve the original duplicate-key failure even
                        // when the first occurrence was recorded in memory.
                        observed.execute([id]).map_err(|e| e.to_string())?;
                        observed.execute([id]).map_err(|e| e.to_string())?;
                    }
                    None => {
                        observed.execute([id]).map_err(|e| e.to_string())?;
                    }
                }
            } else {
                observed.execute([path_bytes]).map_err(|e| e.to_string())?;
            }
            Ok(())
        },
    )?;
    drop(lookup);
    drop(upsert);
    let direct = extent
        .as_ref()
        .is_some_and(|extent| extent.len - extent.seen <= 256);
    #[cfg(test)]
    OBSERVED_BITMAP_DECISION.set(extent.as_ref().map(|_| direct));
    if let Some(extent) = extent.as_ref().filter(|_| !direct) {
        // Many absent IDs: rebuild the original observed set in ascending
        // ID order, retaining any out-of-extent IDs already in the table.
        for id in extent.ids(true) {
            if cancelled.load(Ordering::Relaxed) {
                return Err("搜索已取消。".into());
            }
            observed.execute([id]).map_err(|e| e.to_string())?;
        }
    }
    drop(observed);
    if direct {
        let mut delete = transaction
            .prepare("DELETE FROM documents WHERE id=?1")
            .map_err(|e| e.to_string())?;
        for id in extent.as_ref().expect("direct extent").ids(false) {
            if cancelled.load(Ordering::Relaxed) {
                return Err("搜索已取消。".into());
            }
            // May be an existing hole. A zero-row DELETE is equivalent
            // to the old anti-join; no trigger runs for an absent row.
            delete.execute([id]).map_err(|e| e.to_string())?;
        }
    } else {
        let missing: bool = transaction
        .query_row(
            if observed_ids {
                "SELECT EXISTS(SELECT 1 FROM documents WHERE id NOT IN(SELECT id FROM observed))"
            } else {
                "SELECT EXISTS(SELECT 1 FROM documents WHERE path NOT IN(SELECT path FROM observed))"
            },
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
        if missing {
            transaction
                .execute(
                    if observed_ids {
                        "DELETE FROM documents WHERE id NOT IN(SELECT id FROM observed)"
                    } else {
                        "DELETE FROM documents WHERE path NOT IN(SELECT path FROM observed)"
                    },
                    [],
                )
                .map_err(|e| e.to_string())?;
        }
    }
    #[cfg(test)]
    let query_started = phase_start(snapshot.metrics.phases.is_some());
    #[cfg(test)]
    if let Some(phases) = &mut snapshot.metrics.phases {
        phases.reconcile = query_started
            .expect("enabled phase")
            .duration_since(reconcile_started.expect("enabled phase"));
    }
    query_snapshot(&transaction, root, query, &cancelled, None, &mut snapshot)?;
    #[cfg(test)]
    let commit_started = phase_start(snapshot.metrics.phases.is_some());
    #[cfg(test)]
    if let Some(phases) = &mut snapshot.metrics.phases {
        phases.query = commit_started
            .expect("enabled phase")
            .duration_since(query_started.expect("enabled phase"));
    }
    check_root(root, identity)?;
    if let Some(scope) = explicit_scope {
        scope.verify()?;
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("搜索已取消。".into());
    }
    transaction.commit().map_err(|e| e.to_string())?;
    #[cfg(test)]
    if let Some(phases) = &mut snapshot.metrics.phases {
        phases.commit = phase_elapsed(commit_started);
    }
    snapshot.metrics.elapsed_ms = started.elapsed().as_secs_f64() * 1000.;
    Ok(snapshot)
}

// SQLite owns this text until the next row is advanced. Matching never
// retains it. Avoid copying large bodies into a temporary Rust String;
// malformed/non-text cache entries retain the original typed-get error.
fn matches_row_body(row: &rusqlite::Row<'_>, query: &str) -> Result<bool, String> {
    if let Ok(body) = row.get_ref(2).map_err(|e| e.to_string())?.as_str() {
        return Ok(matches_query(body, query));
    }
    let body: String = row.get(2).map_err(|e| e.to_string())?;
    Ok(matches_query(&body, query))
}

// Current snapshot results and provisional candidates use the same matching,
// ordering and opened-file stamp checks. The provisional bound counts visited
// candidates, including stale rows; the current path remains unbounded.
fn query_snapshot(
    connection: &Connection,
    root: &Path,
    query: &str,
    cancelled: &AtomicBool,
    bound: Option<(usize, Instant)>,
    snapshot: &mut Snapshot,
) -> Result<(), String> {
    query_snapshot_impl(connection, root, query, cancelled, bound, snapshot, false)
}

fn query_snapshot_impl(
    connection: &Connection,
    root: &Path,
    query: &str,
    cancelled: &AtomicBool,
    bound: Option<(usize, Instant)>,
    snapshot: &mut Snapshot,
    legacy_wide_sort: bool,
) -> Result<(), String> {
    let text = query_text(query).unwrap_or("");
    snapshot.metrics.fts_used = text.chars().count() >= 3 && text.len() <= 1024;
    let expression = format!("\"{}\"", text.replace('"', "\"\""));
    let sql_limit = bound
        .filter(|_| snapshot.metrics.fts_used)
        .map(|(maximum, _)| i64::try_from(maximum))
        .transpose()
        .map_err(|error| error.to_string())?;
    // FTS candidates are ordered by metadata, not by their row IDs. A
    // wide sort would copy every body through SQLite's temporary sorter.
    // For non-FTS queries, retain the existing ordered scan whenever the
    // exact index is installed, and leave small unordered lists alone.
    if bound.is_none()
        && !legacy_wide_sort
        && !query.is_empty()
        && snapshot.metrics.large_documents >= 1024
    {
        let narrow = snapshot.metrics.fts_used || !preview_order_available(connection)?;
        if narrow {
            return query_snapshot_narrow(
                connection,
                root,
                query,
                &expression,
                cancelled,
                snapshot,
            );
        }
    }
    let ordered = if sql_limit.is_some() && preview_order_available(connection)? {
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM (SELECT 1 FROM document_search WHERE document_search MATCH ?1 LIMIT 1025)",
                [&expression],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        count > 1024
    } else {
        false
    };
    let sql = if ordered {
        "SELECT path,title,body,stamp FROM documents INDEXED BY notes_preview_order WHERE id IN(SELECT rowid FROM document_search WHERE document_search MATCH ?1) ORDER BY modified DESC,nanos DESC,path LIMIT ?2"
    } else if sql_limit.is_some() {
        "WITH picked AS MATERIALIZED (
            SELECT id FROM documents WHERE id IN(SELECT rowid FROM document_search WHERE document_search MATCH ?1)
            ORDER BY modified DESC,nanos DESC,path LIMIT ?2
        ) SELECT d.path,d.title,d.body,d.stamp FROM picked JOIN documents AS d ON d.id=picked.id ORDER BY d.modified DESC,d.nanos DESC,d.path"
    } else if snapshot.metrics.fts_used {
        "SELECT path,title,body,stamp FROM documents WHERE id IN(SELECT rowid FROM document_search WHERE document_search MATCH ?1) ORDER BY modified DESC,nanos DESC,path"
    } else if query.is_empty() && !legacy_wide_sort {
        // The unfiltered title list doesn't inspect note bodies. Do not put
        // arbitrarily large bodies in SQLite's sorter or copy them into Rust.
        // All rows still undergo the same opened-file and stamp validation.
        "SELECT path,title,'' AS body,stamp FROM documents WHERE ?1 IS NOT NULL ORDER BY modified DESC,nanos DESC,path"
    } else {
        "SELECT path,title,body,stamp FROM documents WHERE ?1 IS NOT NULL ORDER BY modified DESC,nanos DESC,path"
    };
    let mut statement = connection.prepare(sql).map_err(|e| e.to_string())?;
    let mut rows = match sql_limit {
        Some(maximum) => statement.query(params![expression, maximum]),
        None => statement.query([expression]),
    }
    .map_err(|e| e.to_string())?;
    let mut inspected = 0;
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        if bound
            .is_some_and(|(maximum, deadline)| inspected >= maximum || Instant::now() >= deadline)
        {
            break;
        }
        inspected += 1;
        if cancelled.load(Ordering::Relaxed) {
            return Err("搜索已取消。".into());
        }
        accept_snapshot_row(row, root, query, snapshot)?;
    }
    Ok(())
}

fn query_snapshot_narrow(
    connection: &Connection,
    root: &Path,
    query: &str,
    expression: &str,
    cancelled: &AtomicBool,
    snapshot: &mut Snapshot,
) -> Result<(), String> {
    let sql = if snapshot.metrics.fts_used {
        "SELECT id FROM documents WHERE id IN(SELECT rowid FROM document_search WHERE document_search MATCH ?1) ORDER BY modified DESC,nanos DESC,path"
    } else {
        "SELECT id FROM documents WHERE ?1 IS NOT NULL ORDER BY modified DESC,nanos DESC,path"
    };
    let mut ordered = connection.prepare(sql).map_err(|e| e.to_string())?;
    let mut ids = ordered.query([expression]).map_err(|e| e.to_string())?;
    let mut detail = connection
        .prepare("SELECT path,title,body,stamp FROM documents WHERE id=?1")
        .map_err(|e| e.to_string())?;
    while let Some(id) = ids.next().map_err(|e| e.to_string())? {
        if cancelled.load(Ordering::Relaxed) {
            return Err("搜索已取消。".into());
        }
        let id: i64 = id.get(0).map_err(|e| e.to_string())?;
        // The ordered statement remains live, so the lookup uses the same
        // read snapshot (and the production scan's explicit transaction).
        let mut details = detail.query([id]).map_err(|e| e.to_string())?;
        let row = details
            .next()
            .map_err(|e| e.to_string())?
            .ok_or("搜索索引不完整。")?;
        accept_snapshot_row(row, root, query, snapshot)?;
    }
    Ok(())
}

fn accept_snapshot_row(
    row: &rusqlite::Row<'_>,
    root: &Path,
    query: &str,
    snapshot: &mut Snapshot,
) -> Result<(), String> {
    if !matches_row_body(row, query)? {
        return Ok(());
    }
    #[cfg(not(test))]
    {
        validate_snapshot_row(row, root, snapshot)
    }
    #[cfg(test)]
    {
        let sample_started = snapshot.metrics.phases.as_mut().and_then(|phases| {
            // Take the first four (all hits in the sparse fixture), then
            // one per 32. These are samples, not a total or a subtraction
            // oracle for the query phase.
            let sample =
                phases.validation_attempts < 4 || phases.validation_attempts.is_multiple_of(32);
            phases.validation_attempts += 1;
            phase_start(sample)
        });
        let result = validate_snapshot_row(row, root, snapshot);
        if let Some(start) = sample_started {
            let elapsed = start.elapsed();
            let phases = snapshot.metrics.phases.as_mut().expect("enabled phase");
            phases.validation_samples += 1;
            phases.validation_sample_time += elapsed;
        }
        result
    }
}

#[inline]
fn validate_snapshot_row(
    row: &rusqlite::Row<'_>,
    root: &Path,
    snapshot: &mut Snapshot,
) -> Result<(), String> {
    use std::os::unix::ffi::OsStringExt;
    let path = PathBuf::from(std::ffi::OsString::from_vec(
        row.get::<_, Vec<u8>>(0).map_err(|e| e.to_string())?,
    ));
    let Ok(file) = open_member(root, snapshot.root_identity, &path) else {
        return Ok(());
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if stamp(&metadata) != row.get::<_, String>(3).map_err(|e| e.to_string())? {
        return Ok(());
    }
    snapshot
        .versions
        .insert(path.clone(), FileVersion::from(&metadata));
    snapshot
        .rows
        .push((path, row.get(1).map_err(|e| e.to_string())?));
    Ok(())
}

// Opportunistic maintenance only after the complete snapshot is committed
// and queued. Cancel promptly when the next query or window close arrives.
pub(super) fn maintain_preview_order(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    identity: (u64, u64),
    cancelled: &Arc<AtomicBool>,
) -> Result<(), String> {
    let Ok(_lease) = PREVIEW_ORDER_LOCK.try_lock() else {
        return Ok(());
    };
    maintain_preview_order_until(
        root,
        explicit_scope,
        cache,
        identity,
        cancelled,
        Instant::now() + Duration::from_millis(100),
    )
}

fn maintain_preview_order_until(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    identity: (u64, u64),
    cancelled: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<(), String> {
    let stop = || cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline;
    if stop() {
        return Ok(());
    }
    let Some(private) = private_index_metadata(cache)? else {
        return Ok(());
    };
    let path = cache_path(root, cache);
    let Some(cached) = cached_file_metadata(&path)? else {
        return Ok(());
    };
    let same_scope = || -> Result<bool, String> {
        check_root(root, identity)?;
        if let Some(scope) = explicit_scope {
            scope.verify()?;
        }
        Ok(private_index_metadata(cache)?.map(|m| (m.dev(), m.ino()))
            == Some((private.dev(), private.ino()))
            && cached_file_metadata(&path)?.map(|m| (m.dev(), m.ino()))
                == Some((cached.dev(), cached.ino())))
    };
    let mut connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(|error| error.to_string())?;
    let interrupt = cancelled.clone();
    connection
        .progress_handler(
            1000,
            Some(move || interrupt.load(Ordering::Relaxed) || Instant::now() >= deadline),
        )
        .map_err(|error| error.to_string())?;
    if stop() || !same_scope()? || preview_order_available(&connection)? {
        return Ok(());
    }
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let marker: i64 = transaction
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    let version: i64 = transaction
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if marker != APPLICATION_ID || version != 1 || stop() || !same_scope()? {
        return Ok(());
    }
    let matches = transaction
        .query_row(
            "SELECT COUNT(*)=1 FROM scope HAVING SUM(root=?1 AND device=?2 AND inode=?3)=1",
            params![
                root.as_os_str().as_bytes(),
                identity.0.to_string(),
                identity.1.to_string()
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(false);
    let worth_building: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM documents LIMIT 1 OFFSET 1024)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let occupied: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='notes_preview_order')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !matches || !worth_building || occupied || stop() || !same_scope()? {
        return Ok(());
    }
    transaction
        .execute_batch(PREVIEW_ORDER_DDL)
        .map_err(|error| error.to_string())?;
    if stop() || !same_scope()? {
        return Ok(());
    }
    transaction.commit().map_err(|error| error.to_string())
}

// Never expose this as current or actionable results. It can omit new or
// changed notes until the independent reconciliation confirms completeness.
pub(super) struct ProvisionalRows {
    pub rows: super::NotesRows,
}

pub(super) fn search_provisional(
    root: &Path,
    explicit_scope: Option<&NotebookScope>,
    cache: &Path,
    query: &str,
    cancelled: &Arc<AtomicBool>,
    deadline: Instant,
) -> Result<Option<ProvisionalRows>, String> {
    let stop = || cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline;
    let Some(text) = query_text(query) else {
        return Ok(None);
    };
    // A short or tag-only query would walk the whole SQL table.
    if stop() || text.len() > 1024 || text.chars().count() < 3 {
        return Ok(None);
    }
    let Some(private) = private_index_metadata(cache)? else {
        return Ok(None);
    };
    let path = cache_path(root, cache);
    let Some(cached) = cached_file_metadata(&path)? else {
        return Ok(None);
    };
    let mut connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| error.to_string())?;
    connection
        .busy_timeout(Duration::ZERO)
        .map_err(|error| error.to_string())?;
    let interrupt = cancelled.clone();
    connection
        .progress_handler(
            1000,
            Some(move || interrupt.load(Ordering::Relaxed) || Instant::now() >= deadline),
        )
        .map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let marker: i64 = transaction
        .pragma_query_value(None, "application_id", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    let schema_version: i64 = transaction
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| error.to_string())?;
    if marker != APPLICATION_ID || schema_version != 1 || stop() {
        return Ok(None);
    }
    let opened = explicit_scope.map_or_else(|| directory(root), NotebookScope::directory)?;
    let identity = FileVersion::from(&opened.metadata().map_err(|e| e.to_string())?).identity();
    let scope_matches = transaction
        .query_row(
            "SELECT COUNT(*)=1 FROM scope HAVING SUM(root=?1 AND device=?2 AND inode=?3)=1",
            params![
                root.as_os_str().as_bytes(),
                identity.0.to_string(),
                identity.1.to_string()
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(false);
    if !scope_matches {
        return Ok(None);
    }
    let mut snapshot = Snapshot::empty(identity);
    query_snapshot(
        &transaction,
        root,
        query,
        cancelled,
        Some((64, deadline)),
        &mut snapshot,
    )?;
    check_root(root, identity)?;
    if let Some(scope) = explicit_scope {
        scope.verify()?;
    }
    // If the cache directory or database name was rebound, discard the preview.
    if stop()
        || private_index_metadata(cache)?.map(|m| (m.dev(), m.ino()))
            != Some((private.dev(), private.ino()))
        || cached_file_metadata(&path)?.map(|m| (m.dev(), m.ino()))
            != Some((cached.dev(), cached.ino()))
    {
        return Ok(None);
    }
    Ok(Some(ProvisionalRows {
        rows: snapshot.rows,
    }))
}

fn private_index_metadata(cache: &Path) -> Result<Option<fs::Metadata>, String> {
    owned_index_metadata(cache, |metadata| metadata.is_dir())
}
fn cached_file_metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    owned_index_metadata(path, |metadata| metadata.is_file() && metadata.nlink() == 1)
}
fn owned_index_metadata(
    path: &Path,
    valid: impl FnOnce(&fs::Metadata) -> bool,
) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if valid(&metadata)
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0 =>
        {
            Ok(Some(metadata))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub(super) fn scan(
    root: &Path,
    cache: &Path,
    query: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<Snapshot, String> {
    scan_in(root, None, cache, query, cancelled)
}

pub(super) fn scan_in(
    root: &Path,
    scope: Option<&NotebookScope>,
    cache: &Path,
    query: &str,
    cancelled: Arc<AtomicBool>,
) -> Result<Snapshot, String> {
    let started = Instant::now();
    let mut result = match indexed(root, scope, cache, query, cancelled.clone()) {
        Ok(snapshot) => Ok(snapshot),
        Err(error) if !cancelled.load(Ordering::Relaxed) => {
            direct_in(root, scope, query, &cancelled).map(|mut snapshot| {
                snapshot.index_error = Some(error);
                snapshot
            })
        }
        Err(error) => Err(error),
    };
    if let Ok(snapshot) = &mut result {
        snapshot.metrics.elapsed_ms = started.elapsed().as_secs_f64() * 1000.;
    }
    if std::env::var_os("JWM_NOTES_SEARCH_TRACE").is_some() {
        match &result {
            Ok(snapshot) => eprintln!("JWM_NOTES_SEARCH {}", snapshot.metrics_json()),
            Err(error) => eprintln!("JWM_NOTES_SEARCH_ERROR {error}"),
        }
    }
    result
}

#[cfg(test)]
mod tests {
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
        assert!(matches_query("<!-- jwm-tags: İ -->", "tag:i\u{0307}"));
        let expanded = "İ".repeat(64);
        assert!(matches_query(
            &format!("<!-- jwm-tags: {expanded} -->"),
            &format!("tag:{}", expanded.to_lowercase())
        ));
    }

    #[test]
    fn cheap_tag_literal_gate_preserves_markdown_and_unicode_semantics() {
        let padding = "Ordinary 中文 paragraph with punctuation.\n".repeat(80);
        for metadata in [
            "<!-- jwm-tags: work, 中文 -->\n",
            "---\ntags: [work, 中文]\n---\n",
            "#work #中文\n",
            "```markdown\n#work #中文\n```\n",
            "`#work #中文`\n",
            "<!-- jwm-tags: malformed tag -->\n",
        ] {
            for tail in ["", "17", "99", "Kİ ΟΣ", "::::"] {
                let text = format!("{metadata}{padding}{tail}");
                for query in [
                    "tag:work 17",
                    "tag:中文 99",
                    "tag:work tag:中文 17",
                    "tag:work 99",
                    "tag:work :",
                    "tag:work",
                    "tag:work k",
                    "tag:work ος",
                    "tag:work İ",
                    "tag:work ::::",
                    "tag:missing 17",
                    "tag: 17",
                    "17",
                    "",
                ] {
                    TAG_LITERAL_FIRST.set(false);
                    let expected = matches_query(&text, query);
                    TAG_LITERAL_FIRST.set(true);
                    assert_eq!(
                        matches_query(&text, query),
                        expected,
                        "{query} {metadata} {tail}"
                    );
                }
            }
        }
    }

    #[test]
    fn tagged_single_letter_gate_preserves_tag_and_casefold_semantics() {
        for metadata in [
            "<!-- jwm-tags: 甲, work -->\n",
            "---\ntags: [甲, work]\n---\n",
            "#甲 #work\n",
            "~~~markdown\n#甲 #work\n~~~\n",
            "`#甲 #work`\n",
            "<!-- jwm-tags: malformed tag -->\n",
        ] {
            for padding in [0, 1000, 1024, 2000] {
                for suffix in ["", "Z", "z", "K", "İ", "K", "I", "ΟΣ", "q", "zz"] {
                    let body = format!("{metadata}{}{suffix}", "中".repeat(padding / 3));
                    for query in [
                        "tag:甲 z",
                        "tag:甲 k",
                        "tag:甲 i",
                        "tag:work q",
                        "tag:甲 tag:work z",
                        "tag:missing z",
                        "tag:甲 zz",
                        "tag:甲 Z",
                        "tag:甲",
                        "tag:甲 1",
                        "z",
                        "tag:甲 ος",
                        "tag: z",
                    ] {
                        TAG_LETTER_FIRST.set(false);
                        let reference = matches_query(&body, query);
                        TAG_LETTER_FIRST.set(true);
                        assert_eq!(
                            matches_query(&body, query),
                            reference,
                            "{metadata} {padding} {suffix} {query}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn indexed_tagged_single_letter_gate_preserves_order_and_versions() {
        let fixture = Fixture::new("tag-letter-indexed");
        let padding = "Ordinary 中文 paragraph. `#hidden` and repeated words.\n".repeat(80);
        for (i, meta, tail) in [
            (0, "#work", "Z"),
            (1, "#work", ""),
            (2, "#other", "z"),
            (3, "~~~markdown\n#work\n~~~", "z"),
            (4, "#work", "z"),
        ] {
            fs::write(
                fixture.root().join(format!("{i}.md")),
                format!("Title\n{meta}\n{padding}{tail}"),
            )
            .unwrap();
        }
        assert!(fixture.scan("").index_error.is_none());
        let db = Connection::open(cache_path(&fixture.root(), &fixture.cache())).unwrap();
        db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
        drop(db);
        for (query, count) in [
            ("tag:work z", 2),
            ("tag:work q", 0),
            ("tag:work o", 3),
            ("tag:missing o", 0),
            ("tag:work", 3),
        ] {
            TAG_LETTER_FIRST.set(false);
            let old = fixture.scan(query);
            TAG_LETTER_FIRST.set(true);
            let new = fixture.scan(query);
            assert!(old.index_error.is_none() && new.index_error.is_none());
            assert_eq!(old.rows.len(), count);
            assert_eq!(new.rows, old.rows);
            assert_eq!(new.versions, old.versions);
            assert_eq!(new.metrics.reused, 5);
            assert_eq!(new.metrics.read_files, 0);
        }
    }

    #[test]
    #[ignore = "paired actual indexed first-letter scan; not GUI timing"]
    fn benchmark_tag_letter_first() {
        let fixture = Fixture::new("tag-letter-first");
        let root = fixture.root();
        let body = "Ordinary 中文 paragraph. `#hidden` and repeated words.\n".repeat(900);
        for i in 0..512 {
            let tail = if i % 32 == 0 { "Z" } else { "" };
            fs::write(
                root.join(format!("{i:04}.md")),
                format!("Title\n<!-- jwm-tags: work -->\n{body}{tail}"),
            )
            .unwrap();
        }
        let warm = fixture.scan("");
        assert!(warm.index_error.is_none());
        assert_eq!(warm.rows.len(), 512);
        let db = Connection::open(cache_path(&root, &fixture.cache())).unwrap();
        db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
        drop(db);
        for (query, count) in [
            ("tag:work q", 0),
            ("tag:work z", 16),
            ("tag:work o", 512),
            ("tag:missing o", 0),
            ("tag:work", 512),
        ] {
            TAG_LETTER_FIRST.set(false);
            let reference = fixture.scan(query);
            assert_eq!(reference.rows.len(), count);
            let run = |candidate| {
                TAG_LETTER_FIRST.set(candidate);
                let result = fixture.scan(query);
                assert!(result.index_error.is_none());
                assert_eq!(result.rows, reference.rows);
                assert_eq!(result.versions, reference.versions);
                assert_eq!(result.metrics.reused, 512);
                assert_eq!(result.metrics.read_files, 0);
                result.metrics.elapsed_ms
            };
            for pair in 0..16 {
                let control = pair % 4 >= 2;
                let (old, new) = if pair % 2 == 0 {
                    (run(false), run(!control))
                } else {
                    let new = run(!control);
                    (run(false), new)
                };
                println!("TAG_LETTER_PAIR,{query},{pair},{control},{old:.6},{new:.6}");
            }
        }
        TAG_LETTER_FIRST.set(true);
    }

    #[test]
    fn indexed_tag_literal_gate_preserves_sorted_rows_and_versions() {
        let fixture = Fixture::new("tag-literal-indexed");
        let body = "Ordinary 中文 paragraph. `#hidden` and repeated words.\n".repeat(80);
        for (index, metadata, tail) in [
            (0, "<!-- jwm-tags: work -->", "17"),
            (1, "<!-- jwm-tags: work -->", ""),
            (2, "#other", "17"),
            (3, "```markdown\n#work\n```", "17"),
            (4, "#work", "17"),
        ] {
            fs::write(
                fixture.root().join(format!("{index}.md")),
                format!("Title\n{metadata}\n{body}{tail}"),
            )
            .unwrap();
        }
        assert!(fixture.scan("").index_error.is_none());
        let db = Connection::open(cache_path(&fixture.root(), &fixture.cache())).unwrap();
        db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
        drop(db);
        for (query, count) in [
            ("tag:work 17", 2),
            ("tag:work 99", 0),
            ("tag:work .", 3),
            ("tag:hidden 17", 0),
            ("tag:work", 3),
        ] {
            TAG_LITERAL_FIRST.set(false);
            let before = fixture.scan(query);
            TAG_LITERAL_FIRST.set(true);
            let after = fixture.scan(query);
            assert!(before.index_error.is_none() && after.index_error.is_none());
            assert_eq!(before.rows.len(), count);
            assert_eq!(after.rows, before.rows);
            assert_eq!(after.versions, before.versions);
            assert_eq!(after.metrics.reused, 5);
            assert_eq!(after.metrics.read_files, 0);
        }
    }

    #[test]
    #[ignore = "paired actual indexed scan benchmark; no GUI timing"]
    fn benchmark_tag_literal_first() {
        let fixture = Fixture::new("tag-literal-first");
        let root = fixture.root();
        let body = "Ordinary 中文 paragraph. `#hidden` and repeated words.\n".repeat(900);
        for i in 0..512 {
            let tail = if i % 32 == 0 { "17" } else { "" };
            fs::write(
                root.join(format!("{i:04}.md")),
                format!("Title\n<!-- jwm-tags: work -->\n{body}{tail}"),
            )
            .unwrap();
        }
        let warm = fixture.scan("");
        assert!(warm.index_error.is_none());
        assert_eq!(warm.rows.len(), 512);
        let db = Connection::open(cache_path(&root, &fixture.cache())).unwrap();
        db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
        drop(db);
        for (query, count) in [
            ("tag:work 99", 0),
            ("tag:work 17", 16),
            ("tag:work .", 512),
            ("tag:missing .", 0),
            ("tag:work", 512),
        ] {
            TAG_LITERAL_FIRST.set(false);
            let reference = fixture.scan(query);
            assert_eq!(reference.rows.len(), count);
            let run = |candidate| {
                TAG_LITERAL_FIRST.set(candidate);
                let result = fixture.scan(query);
                assert!(result.index_error.is_none());
                assert_eq!(result.rows, reference.rows);
                assert_eq!(result.versions, reference.versions);
                assert_eq!(result.metrics.reused, 512);
                assert_eq!(result.metrics.read_files, 0);
                result.metrics.elapsed_ms
            };
            for pair in 0..16 {
                let control = pair % 4 >= 2;
                let (old, new) = if pair % 2 == 0 {
                    (run(false), run(!control))
                } else {
                    let new = run(!control);
                    (run(false), new)
                };
                println!("TAG_LITERAL_PAIR,{query},{pair},{control},{old:.6},{new:.6}");
            }
        }
        TAG_LITERAL_FIRST.set(true);
    }

    #[test]
    fn ascii_literal_positive_proof_preserves_unicode_lowercase_matching() {
        for value in (0..=0x10ffff).filter_map(char::from_u32) {
            let text = format!("{value}needle{value} AbC {value}");
            assert_eq!(
                contains_folded_literal(&text, "needle"),
                text.to_lowercase().contains("needle")
            );
        }
        for text in [
            "ΟΣ",
            "ΟΣΑ",
            "ΟΣ needle Σ",
            "İ KELVIN K",
            "中文 ASCII needle",
            "é e\u{301}",
        ] {
            for needle in [
                "ος",
                "οσ",
                "σ",
                "ς",
                "needle",
                "Needle",
                "missing",
                "",
                "ascii",
                "k",
                "i",
                "i\u{0307}",
                "é",
                "e\u{301}",
            ] {
                assert_eq!(
                    contains_folded_literal(text, needle),
                    text.to_lowercase().contains(needle)
                );
            }
        }
    }

    #[test]
    fn bounded_ascii_case_proof_matches_full_unicode_lowering() {
        let tail = " long mixed body 中文 ΟΣ İ K ".repeat(48);
        for head in [
            "中文 NeEdLe!",
            "NeEdLe 中文",
            "中文 NEEDLE with Spaces",
            "中文 ΟΣΑ ΟΣ",
            "中文 İ K",
            "纯中文",
            "ASCII NeEdLe without early Unicode",
            "中文 e\u{301} é",
        ] {
            let text = format!("{head}{tail}");
            for needle in [
                "needle",
                "needle with spaces",
                "Needle",
                "missing",
                "",
                "ος",
                "οσ",
                "i",
                "i\u{0307}",
                "k",
                "é",
                "e\u{301}",
                "中文",
            ] {
                assert_eq!(
                    contains_folded_literal(&text, needle),
                    text.to_lowercase().contains(needle)
                );
            }
        }
        // Boundaries are byte-based: a partial UTF-8 character cannot
        // produce an ASCII positive match. The fallback still sees the
        // whole string, including an occurrence crossing the prefix end.
        for head in [
            format!("中文{}NeEdLe", "x".repeat(247)),
            format!("中文{}中文NeEdLe", "x".repeat(247)),
            format!("中文{}NeEdLe", "x".repeat(250)),
        ] {
            let text = format!("{head}{tail}");
            assert!(contains_folded_literal(&text, "needle"));
            assert_eq!(
                contains_folded_literal(&text, "needle missing"),
                text.to_lowercase().contains("needle missing")
            );
        }
    }

    #[test]
    fn ascii_lowercase_mapping_exceptions_and_mixed_misses_are_exact() {
        // Re-evaluate the mapping table with every supported Rust/Unicode
        // version. The fast path depends on this exact, narrow property,
        // not on normalizing or omitting Unicode from the searched note.
        let mut introduces_ascii = Vec::new();
        for ch in (128..=0x10ffff).filter_map(char::from_u32) {
            if ch.to_lowercase().any(|c| c.is_ascii()) {
                introduces_ascii.push(ch);
            }
        }
        assert_eq!(introduces_ascii, ['İ', 'K']);
        for middle in ["", "ΟΣ", "ΟΣΑ", "K", "İ", "İK", "e\u{301}", "中文", "Å"] {
            for head in ["中文", "中文 NeEdLe", "中文 NEEDLE missing"] {
                let text = format!("{head}{} {middle} NeEdLe", " longBody 中文 Σ ".repeat(1024));
                for needle in [
                    "needle",
                    "needle missing",
                    "zz",
                    "a",
                    "k",
                    "i",
                    "ki",
                    "i k",
                    "k needle",
                    "i needle",
                    "longbody",
                    "ος",
                    "οσ",
                    "i\u{0307}",
                    "Needle",
                    "中文",
                    "",
                ] {
                    assert_eq!(
                        contains_folded_literal(&text, needle),
                        text.to_lowercase().contains(needle),
                        "{middle:?} {head:?} {needle:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn case_free_ascii_literals_keep_exact_whole_string_lowercase() {
        // All Unicode scalars must preserve an ASCII non-letter or
        // remain a separator between two such bytes after lowercasing.
        for ch in (0..=0x10ffff).filter_map(char::from_u32) {
            let mut lower = ch.to_lowercase();
            let first = lower.next().expect("lowercase is nonempty");
            if ch.is_ascii() && !ch.is_ascii_alphabetic() {
                assert_eq!(first, ch);
                assert!(lower.next().is_none());
            } else {
                assert!(!first.is_ascii() || first.is_ascii_alphabetic());
                assert!(lower.all(|c| !c.is_ascii() || c.is_ascii_alphabetic()));
            }
        }
        for middle in [
            "", "K", "İ", "ΟΣ", "９", "中文", "Ａ", "é", "e\u{301}", "💬", "\0",
        ] {
            for head in ["中文".repeat(512), "HEADER ".repeat(200), String::new()] {
                let text = format!("{head}9{middle}7 2026-12-29 12:34 --");
                let reference = text.to_lowercase();
                for needle in [
                    "",
                    "97",
                    "9",
                    "7",
                    "2026-12-29",
                    "2026-12-28",
                    "12:34",
                    "12:35",
                    "--",
                    "---",
                    " ",
                    "\0",
                    "9k7",
                    "9i7",
                    "ος",
                    "９",
                ] {
                    assert_eq!(
                        contains_folded_literal(&text, needle),
                        reference.contains(needle),
                        "{middle:?} {needle:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn special_ascii_projection_keeps_exact_substrings_across_mappings() {
        let prefix = "中文 ΟΣ ".repeat(400);
        for suffix in [
            "Kİ",
            "İK",
            "aKB",
            "aİB",
            "KKİİ",
            "xKİY",
            "K\u{0307}İ",
            "ＡＫＩ K and İ",
            "ΩΣKİé",
            "K\u{0307}I",
            "Kİ\0",
        ] {
            let text = format!("{prefix}{suffix}");
            let reference = text.to_lowercase();
            for needle in [
                "ki",
                "ik",
                "k",
                "i",
                "kk",
                "ii",
                "a",
                "akb",
                "aib",
                "ai",
                "kiy",
                "xki",
                "i y",
                "k i",
                "K",
                "i\u{0307}",
                "ς",
                "σ",
                "é",
                "ki\0",
                "missing",
            ] {
                assert_eq!(
                    contains_folded_literal(&text, needle),
                    reference.contains(needle),
                    "{suffix:?} {needle:?}"
                );
            }
        }
    }

    #[test]
    fn ascii_header_admission_preserves_whole_string_lowercase() {
        // Sample admission is byte-based, including partial UTF-8 at 1 KiB.
        // The actual match must still account for all source bytes.
        for header in [0, 254, 255, 256, 257, 1021, 1022, 1023, 1024, 1025, 4096] {
            for middle in ["中文", "Kİ", "İK", "Σ", "é", ""] {
                for suffix in ["NeEdLe", "aKB", "aİB", "ΟΣ", ""] {
                    let text = format!(
                        "{}{middle}{}{suffix}",
                        "X".repeat(header),
                        " Body 中文 ΟΣ ".repeat(300)
                    );
                    let reference = text.to_lowercase();
                    for needle in [
                        "needle", "body", "missing", "ki", "ik", "akb", "aib", "ai", "k", "i",
                        "i\u{307}", "οσ", "ος", "Needle", "中文", "",
                    ] {
                        assert_eq!(
                            contains_folded_literal(&text, needle),
                            reference.contains(needle),
                            "{header} {middle:?} {suffix:?} {needle:?}"
                        );
                    }
                }
            }
        }
        for text in ["ASCII HEADER X".repeat(200), "Late NeedLe ".repeat(300)] {
            for needle in ["needle", "header", "missing", "k", "i", "Needle"] {
                assert_eq!(
                    contains_folded_literal(&text, needle),
                    text.to_lowercase().contains(needle)
                );
            }
        }
    }

    #[test]
    fn indexed_ascii_header_mixed_body_preserves_order_and_versions() {
        let fixture = Fixture::new("ascii-header-mixed-body");
        let root = fixture.root();
        let head = "English front matter ".repeat(18);
        let body = "中文 ΟΣ ".repeat(512);
        for (name, suffix) in [
            ("hit.md", "Kİ"),
            ("reverse.md", "İK"),
            ("separator.md", "K\u{307}İ"),
            ("ascii.md", "KI"),
        ] {
            let text = format!("{head}\n{body}{suffix}");
            assert!(text.as_bytes()[..256].is_ascii());
            assert!(!text.as_bytes()[..1024].is_ascii());
            fs::write(root.join(name), text).unwrap();
        }
        let direct = direct(&root, "ki", &AtomicBool::new(false)).unwrap();
        for _ in 0..2 {
            let result = fixture.scan("ki");
            assert!(!result.metrics.fts_used && result.index_error.is_none());
            assert_eq!(result.rows, direct.rows);
            assert_eq!(result.versions, direct.versions);
            assert_eq!(result.rows.len(), 2);
            assert!(result.versions.contains_key(&root.join("hit.md")));
            assert!(result.versions.contains_key(&root.join("ascii.md")));
            assert!(!result.versions.contains_key(&root.join("reverse.md")));
            assert!(!result.versions.contains_key(&root.join("separator.md")));
        }
    }

    #[test]
    fn single_ascii_letter_fold_preserves_unicode_matches() {
        // The exhaustive Unicode mapping-table guard above proves that
        // no other non-ASCII scalar introduces an ASCII lowercase byte.
        for value in (0..=0x10ffff).filter_map(char::from_u32) {
            let mut buffer = [0; 4];
            let text = value.encode_utf8(&mut buffer);
            let original = text.to_lowercase();
            for query in ["a", "i", "k", "z"] {
                assert_eq!(
                    contains_folded_literal(text, query),
                    original.contains(query),
                    "{value:?} {query}"
                );
            }
        }
        for body in ["中文 Σ Body", "ASCII BODY", "Kİ", "é K", "İ̇", "ı", "\0"] {
            let text = body.repeat(4096);
            let original = text.to_lowercase();
            for byte in b'a'..=b'z' {
                let needle = char::from(byte).to_string();
                assert_eq!(
                    contains_folded_literal(&text, &needle),
                    original.contains(&needle)
                );
            }
        }
    }

    #[test]
    fn indexed_single_ascii_letter_fold_keeps_exact_versions_and_order() {
        let fixture = Fixture::new("single-ascii-letter-fold");
        let root = fixture.root();
        for (name, tail) in [
            ("lower.md", "k"),
            ("upper.md", "K"),
            ("kelvin.md", "K"),
            ("miss.md", "İı"),
        ] {
            fs::write(
                root.join(name),
                format!("{}{tail}", "中文 Body ".repeat(8192)),
            )
            .unwrap();
        }
        let expected = direct(&root, "k", &AtomicBool::new(false)).unwrap();
        assert_eq!(expected.rows.len(), 3);
        assert!(expected.versions.contains_key(&root.join("lower.md")));
        assert!(expected.versions.contains_key(&root.join("upper.md")));
        assert!(expected.versions.contains_key(&root.join("kelvin.md")));
        for _ in 0..2 {
            let result = fixture.scan("k");
            assert!(!result.metrics.fts_used && result.index_error.is_none());
            assert_eq!(result.rows, expected.rows);
            assert_eq!(result.versions, expected.versions);
        }
        let replacement = root.join("replacement.tmp");
        fs::write(&replacement, "中文 Body ".repeat(8192)).unwrap();
        fs::rename(replacement, root.join("kelvin.md")).unwrap();
        let result = fixture.scan("k");
        assert!(result.index_error.is_none());
        assert_eq!(result.rows.len(), 2);
        assert_eq!(
            result.versions,
            direct(&root, "k", &AtomicBool::new(false))
                .unwrap()
                .versions
        );
        assert!(!result.versions.contains_key(&root.join("kelvin.md")));
    }

    #[test]
    fn concentrated_special_run_uses_exact_unicode_fallback() {
        let text = "Kİ".repeat(5000);
        let original = text.to_lowercase();
        for needle in ["ki", "ik", "kk", "ii", "i k", "english", "i", "k"] {
            assert_eq!(
                contains_folded_literal(&text, needle),
                original.contains(needle)
            );
        }
    }

    #[test]
    fn borrowed_sqlite_text_preserves_matching_and_typed_errors() {
        let db = Connection::open_in_memory().unwrap();
        for expression in [
            "'中文 NeEdLe'",
            "'<!-- jwm-tags: Work --> Needle'",
            "'ΟΣΑ ΟΣ'",
            "CAST(X'FF' AS TEXT)",
            "X'4142'",
            "NULL",
            "42",
            "1.5",
        ] {
            let sql = format!("SELECT 0,0,{expression}");
            let mut statement = db.prepare(&sql).unwrap();
            let mut rows = statement.query([]).unwrap();
            let row = rows.next().unwrap().unwrap();
            for query in ["needle", "tag:work needle", "ος", "", "missing"] {
                let baseline = row
                    .get::<_, String>(2)
                    .map(|body| matches_query(&body, query))
                    .map_err(|error| error.to_string());
                assert_eq!(matches_row_body(row, query), baseline);
            }
        }
    }

    use super::*;
    use std::{
        io::Write,
        os::unix::fs::PermissionsExt,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "jwm-notes-fts-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(root.join("notes")).unwrap();
            Self(root)
        }
        fn root(&self) -> PathBuf {
            self.0.join("notes")
        }
        fn cache(&self) -> PathBuf {
            self.0.join("cache")
        }
        fn scan(&self, query: &str) -> Snapshot {
            scan(
                &self.root(),
                &self.cache(),
                query,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct PhaseGuard;

    impl PhaseGuard {
        fn enable() -> Self {
            assert!(!PROFILE_INDEXED_SCAN.replace(true));
            Self
        }
    }

    impl Drop for PhaseGuard {
        fn drop(&mut self) {
            PROFILE_INDEXED_SCAN.set(false);
        }
    }

    #[test]
    fn indexed_phase_receipts_preserve_results_and_versions() {
        let fixture = Fixture::new("phase-correctness");
        let root = fixture.root();
        for index in 0..65 {
            let text = if index < 64 { "x" } else { "z" };
            fs::write(
                root.join(format!("{index:04}.md")),
                format!(
                    "Note
{text}
"
                ),
            )
            .unwrap();
        }
        assert!(fixture.scan("").index_error.is_none());
        for (query, expected) in [("x", 64), ("z", 1), ("q", 0)] {
            let reference = fixture.scan(query);
            let profiled = {
                let _guard = PhaseGuard::enable();
                fixture.scan(query)
            };
            assert!(reference.metrics.phases.is_none());
            assert!(profiled.index_error.is_none());
            assert_eq!(reference.rows, profiled.rows);
            assert_eq!(reference.versions, profiled.versions);
            assert_eq!(profiled.rows.len(), expected);
            let phases = profiled.metrics.phases.unwrap();
            assert_eq!(phases.validation_attempts, expected);
            assert_eq!(
                phases.validation_samples,
                expected.min(4) + expected.saturating_sub(1) / 32
            );
            assert!(phases.validation_sample_time <= phases.query);
        }
        {
            let _guard = PhaseGuard::enable();
            assert!(
                scan(
                    &root,
                    &fixture.cache(),
                    "x",
                    Arc::new(AtomicBool::new(true)),
                )
                .is_err()
            );
        }
        let after_cancel = fixture.scan("x");
        assert!(after_cancel.metrics.phases.is_none());
        assert_eq!(after_cancel.rows.len(), 64);
        assert_eq!(after_cancel.metrics.reused, 65);
    }

    #[test]
    #[ignore = "paired warm-index phase diagnostic on disposable files"]
    fn benchmark_indexed_scan_phases() {
        let fixture = Fixture::new("phase-benchmark");
        let root = fixture.root();
        // Same exact corpus for broad, sparse and no-match one-letter queries.
        // No difference in corpus length, schema, index or file identities.
        let body = "Note paragraph 中文
"
        .repeat(512);
        for index in 0..2048 {
            let x = if index < 2047 { 'x' } else { '-' };
            let z = if index % 512 == 0 { 'z' } else { '-' };
            fs::write(
                root.join(format!("{index:04}.md")),
                format!(
                    "{body}{x}{z}
"
                ),
            )
            .unwrap();
        }
        let warm = fixture.scan("");
        assert!(warm.index_error.is_none());
        assert_eq!(warm.rows.len(), 2048);
        let db = Connection::open(cache_path(&root, &fixture.cache())).unwrap();
        db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
        drop(db);
        for (query, count) in [("x", 2047), ("z", 4), ("q", 0)] {
            let reference = fixture.scan(query);
            assert!(reference.index_error.is_none());
            assert_eq!(reference.rows.len(), count);
            let run = |profile: bool| {
                let _guard = profile.then(PhaseGuard::enable);
                let result = fixture.scan(query);
                assert!(result.index_error.is_none());
                assert_eq!(result.rows, reference.rows);
                assert_eq!(result.versions, reference.versions);
                assert_eq!(result.metrics.observed, 2048);
                assert_eq!(result.metrics.reused, 2048);
                assert_eq!(result.metrics.read_files, 0);
                assert!(!result.metrics.fts_used);
                result
            };
            for pair in 0..16 {
                let control = pair % 4 >= 2;
                let (baseline, candidate) = if pair % 2 == 0 {
                    (run(false), run(!control))
                } else {
                    let candidate = run(!control);
                    (run(false), candidate)
                };
                let phases = candidate.metrics.phases.as_ref();
                if let Some(phases) = phases {
                    assert_eq!(phases.validation_attempts, count);
                    assert_eq!(
                        phases.validation_samples,
                        count.min(4) + count.saturating_sub(1) / 32
                    );
                    assert!(phases.validation_sample_time <= phases.query);
                } else {
                    assert!(control);
                }
                let ms = |d: Duration| d.as_secs_f64() * 1000.;
                println!(
                    "NOTES_PHASES,{},{}",
                    pair,
                    serde_json::json!({
                        "query": query, "matches": count, "control": control,
                        "warmup": pair < 4,
                        "baseline_ms": baseline.metrics.elapsed_ms,
                        "candidate_ms": candidate.metrics.elapsed_ms,
                        "phases": phases.map(|p| serde_json::json!({
                            "setup_ms": ms(p.setup), "reconcile_ms": ms(p.reconcile),
                            "query_ms": ms(p.query), "commit_ms": ms(p.commit),
                            "validation_attempts": p.validation_attempts,
                            "validation_samples": p.validation_samples,
                            "validation_sample_ms": ms(p.validation_sample_time),
                        })),
                    })
                );
            }
        }
    }

    fn preview(fixture: &Fixture, query: &str) -> Option<ProvisionalRows> {
        search_provisional(
            &fixture.root(),
            None,
            &fixture.cache(),
            query,
            &Arc::new(AtomicBool::new(false)),
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap()
    }

    #[test]
    fn indexed_short_ascii_queries_keep_late_hits_and_unicode_exceptions() {
        let fixture = Fixture::new("mixed-short-query");
        let root = fixture.root();
        let body = "中文 ΟΣ ".repeat(400);
        for (name, marker) in [
            ("late.md", "XY"),
            ("kelvin.md", "K"),
            ("dotted.md", "İ"),
            ("miss.md", "Ω"),
        ] {
            fs::write(root.join(name), format!("中文\n{body}{marker}")).unwrap();
        }
        for (query, expected) in [
            ("xy", Some("late.md")),
            ("k", Some("kelvin.md")),
            ("i", Some("dotted.md")),
            ("zz", None),
            ("ki", None),
        ] {
            let result = fixture.scan(query);
            assert!(!result.metrics.fts_used);
            assert_eq!(result.rows.len(), usize::from(expected.is_some()));
            if let Some(name) = expected {
                assert_eq!(result.rows[0].0, root.join(name));
                assert!(result.versions.contains_key(&root.join(name)));
            }
            assert!(result.index_error.is_none());
        }
    }

    #[test]
    fn indexed_case_free_literals_preserve_rows_and_versions() {
        let fixture = Fixture::new("case-free-ascii");
        let root = fixture.root();
        let body = format!("{}{}", "HEADER ".repeat(200), "中文 ΟΣ K İ ".repeat(512));
        for (name, marker) in [
            ("actual.md", "17 2026-12-29 12:34"),
            ("separated.md", "1K7 2026-12-28 12:35"),
            ("wide.md", "１７ ２０２６-１２-２９"),
            ("miss.md", "nothing"),
        ] {
            fs::write(root.join(name), format!("{body}{marker}")).unwrap();
        }
        for (query, expected) in [
            ("17", Some("actual.md")),
            ("2026-12-29", Some("actual.md")),
            ("12:34", Some("actual.md")),
            ("99", None),
            ("---", None),
        ] {
            let direct = direct(&root, query, &AtomicBool::new(false)).unwrap();
            for _ in 0..2 {
                let result = fixture.scan(query);
                assert!(result.index_error.is_none());
                assert_eq!(result.rows, direct.rows);
                assert_eq!(result.versions, direct.versions);
                assert_eq!(result.rows.len(), usize::from(expected.is_some()));
                if let Some(name) = expected {
                    assert_eq!(result.rows[0].0, root.join(name));
                    assert!(result.versions.contains_key(&root.join(name)));
                }
            }
        }
    }

    #[test]
    fn indexed_cross_mapping_ascii_query_preserves_order_and_versions() {
        let fixture = Fixture::new("mixed-special-query");
        let root = fixture.root();
        let body = "中文 ΟΣ ".repeat(512);
        for (name, suffix) in [
            ("hit.md", "Kİ"),
            ("reverse.md", "İK"),
            ("separator.md", "K\u{0307}İ"),
            ("ascii.md", "KI"),
        ] {
            fs::write(root.join(name), format!("中文\n{body}{suffix}")).unwrap();
        }
        let direct = direct(&root, "ki", &AtomicBool::new(false)).unwrap();
        for _ in 0..2 {
            let result = fixture.scan("ki");
            assert!(!result.metrics.fts_used && result.index_error.is_none());
            assert_eq!(result.rows, direct.rows);
            assert_eq!(result.versions, direct.versions);
            assert_eq!(result.rows.len(), 2);
            assert!(result.versions.contains_key(&root.join("hit.md")));
            assert!(result.versions.contains_key(&root.join("ascii.md")));
            assert!(!result.versions.contains_key(&root.join("reverse.md")));
            assert!(!result.versions.contains_key(&root.join("separator.md")));
        }
    }

    #[test]
    fn provisional_reads_cache_without_creating_it_or_claiming_new_hits() {
        let fixture = Fixture::new("preview");
        assert!(preview(&fixture, "needle").is_none());
        assert!(!fixture.cache().exists());
        let root = fixture.root();
        let unchanged = root.join("existing.md");
        let edited = root.join("edited.md");
        let replaced = root.join("replaced.md");
        for path in [&unchanged, &edited, &replaced] {
            fs::write(path, "Title\nneedle\n").unwrap();
        }
        assert_eq!(fixture.scan("needle").rows.len(), 3);
        fs::write(&edited, "A longer note with the same needle\n").unwrap();
        fs::rename(&replaced, fixture.0.join("outside.md")).unwrap();
        fs::write(&replaced, "Title\nneedle\n").unwrap();
        assert_ne!(
            fs::metadata(&replaced).unwrap().ino(),
            fs::metadata(fixture.0.join("outside.md")).unwrap().ino()
        );
        fs::write(root.join("new.md"), "New needle\n").unwrap();

        let result = preview(&fixture, "needle").unwrap();
        assert_eq!(result.rows, [(unchanged, "Title".to_owned())]);
        assert_eq!(fixture.scan("needle").rows.len(), 4);
        assert_eq!(preview(&fixture, "needle").unwrap().rows.len(), 4);
    }

    #[test]
    fn provisional_refuses_moved_root_unsafe_cache_and_cancelled_or_short_queries() {
        let fixture = Fixture::new("preview-scope");
        let root = fixture.root();
        fs::write(root.join("a.md"), "needle").unwrap();
        assert_eq!(fixture.scan("needle").rows.len(), 1);
        for query in ["n", "中", "中文", "tag:work"] {
            assert!(preview(&fixture, query).is_none(), "{query}");
        }
        assert!(
            search_provisional(
                &root,
                None,
                &fixture.cache(),
                "needle",
                &Arc::new(AtomicBool::new(true)),
                Instant::now() + Duration::from_secs(2)
            )
            .unwrap()
            .is_none()
        );
        assert!(
            search_provisional(
                &root,
                None,
                &fixture.cache(),
                "needle",
                &Arc::new(AtomicBool::new(false)),
                Instant::now()
            )
            .unwrap()
            .is_none()
        );
        let cache = cache_path(&root, &fixture.cache());
        let moved_cache = fixture.0.join("cache-original.sqlite3");
        fs::rename(&cache, &moved_cache).unwrap();
        std::os::unix::fs::symlink(&moved_cache, &cache).unwrap();
        assert!(preview(&fixture, "needle").is_none());
        fs::remove_file(&cache).unwrap();
        fs::rename(&moved_cache, &cache).unwrap();
        fs::rename(&root, fixture.0.join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.md"), "needle").unwrap();
        assert!(preview(&fixture, "needle").is_none());
        assert_eq!(fixture.scan("needle").rows.len(), 1);
    }

    #[test]
    fn provisional_reads_previous_commit_while_reconciliation_holds_write_lock() {
        let fixture = Fixture::new("preview-wal");
        let original = fixture.root().join("note.md");
        fs::write(&original, "Index title\nneedle").unwrap();
        assert_eq!(fixture.scan("needle").rows.len(), 1);
        let mut writer = Connection::open(cache_path(&fixture.root(), &fixture.cache())).unwrap();
        let transaction = writer
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            transaction
                .execute("UPDATE documents SET title='Uncommitted'", [])
                .unwrap(),
            1
        );
        assert_eq!(
            preview(&fixture, "needle").unwrap().rows,
            [(original.clone(), "Index title".to_owned())]
        );
        transaction.commit().unwrap();
        assert_eq!(
            preview(&fixture, "needle").unwrap().rows,
            [(original, "Uncommitted".to_owned())]
        );
    }

    #[test]
    fn provisional_candidates_are_bounded_without_capping_the_final_query() {
        let fixture = Fixture::new("preview-cap");
        for n in 0..90 {
            fs::write(fixture.root().join(format!("{n:03}.md")), "needle").unwrap();
        }
        let scanned = fixture.scan("needle");
        assert_eq!(scanned.rows.len(), 90);
        assert_eq!(
            preview(&fixture, "needle").unwrap().rows,
            scanned.rows[..64]
        );
    }

    #[test]
    fn ordered_preview_requires_exact_index_and_keeps_prefix_bound() {
        let fixture = Fixture::new("preview-ordered-prefix");
        for n in 0..1100 {
            fs::write(fixture.root().join(format!("{n:04}.md")), "needle").unwrap();
        }
        let scanned = fixture.scan("needle");
        assert_eq!(scanned.rows.len(), 1100);
        let db = Connection::open(cache_path(&fixture.root(), &fixture.cache())).unwrap();
        assert!(!preview_order_available(&db).unwrap());
        // An index with the right name but a different definition is left
        // alone. The legacy cache remains usable without rebuilding it.
        db.execute_batch("CREATE INDEX notes_preview_order ON documents(path)")
            .unwrap();
        assert!(!preview_order_available(&db).unwrap());
        assert_eq!(
            preview(&fixture, "needle").unwrap().rows,
            scanned.rows[..64]
        );
        let cancel = Arc::new(AtomicBool::new(false));
        // The optional production DDL refuses an unrelated object with the
        // same name. Test the actual transaction with a generous deadline.
        let maintain = || {
            maintain_preview_order_until(
                &fixture.root(),
                None,
                &fixture.cache(),
                scanned.root_identity,
                &cancel,
                Instant::now() + Duration::from_secs(5),
            )
        };
        maintain().unwrap();
        assert!(!preview_order_available(&db).unwrap());
        assert_eq!(
            db.query_row(PREVIEW_ORDER_QUERY, [], |row| row.get::<_, String>(0))
                .unwrap(),
            "CREATE INDEX notes_preview_order ON documents(path)"
        );
        db.execute_batch("DROP INDEX notes_preview_order").unwrap();
        cancel.store(true, Ordering::Relaxed);
        maintain().unwrap();
        assert!(!preview_order_available(&db).unwrap());
        cancel.store(false, Ordering::Relaxed);
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(
            maintain().is_err(),
            "maintenance must not wait for another writer"
        );
        db.execute_batch("ROLLBACK").unwrap();
        assert!(!preview_order_available(&db).unwrap());
        maintain().unwrap();
        assert!(preview_order_available(&db).unwrap());
        assert_eq!(
            preview(&fixture, "needle").unwrap().rows,
            scanned.rows[..64]
        );
        for (path, _) in &scanned.rows[..64] {
            fs::write(path, "not the cached body").unwrap();
        }
        assert!(preview(&fixture, "needle").unwrap().rows.is_empty());
        assert_eq!(fixture.scan("needle").rows, scanned.rows[64..]);
    }

    #[test]
    fn actual_trigram_index_preserves_substring_punctuation_unicode_and_portable_tags() {
        let fixture = Fixture::new("semantics");
        fs::write(
            fixture.root().join("a.md"),
            "Project Ω\nNeedle x=1 \"quote\" 中文文档\n<!-- jwm-tags: Work, 中文 -->\n",
        )
        .unwrap();
        fs::write(
            fixture.root().join("b.txt"),
            "Other\nneedle  with spaces\n```md\n<!-- jwm-tags: work -->\n```\n",
        )
        .unwrap();
        fs::create_dir(fixture.root().join("nested")).unwrap();
        fs::write(
            fixture.root().join("nested/note.md"),
            "Nested\n[[id:0123456789abcdef0123456789abcdef|needle]]\n",
        )
        .unwrap();
        fs::write(fixture.root().join("invalid.txt"), b"invalid \xff").unwrap();
        let outside = fixture.0.join("outside.md");
        fs::write(&outside, "needle outside must stay out").unwrap();
        std::os::unix::fs::symlink(&outside, fixture.root().join("alias.md")).unwrap();
        for query in [
            "needle",
            "eed",
            "a",
            "中文",
            "中文文档",
            "x=1",
            "\"quote\"",
            "needle  with spaces",
            "[[id:",
            "tag:work needle",
            "tag:中文",
            "tag:",
        ] {
            let snapshot = fixture.scan(query);
            assert!(
                snapshot.index_error.is_none(),
                "{query:?}: {:?}",
                snapshot.index_error
            );
            let direct = direct(&fixture.root(), query, &AtomicBool::new(false)).unwrap();
            assert_eq!(snapshot.rows, direct.rows, "{query:?}");
            assert!(
                snapshot
                    .rows
                    .iter()
                    .all(|(path, _)| path != &fixture.root().join("alias.md"))
            );
        }
        let snapshot = fixture.scan("needle");
        assert!(snapshot.metrics.fts_used);
        let database = cache_path(&fixture.root(), &fixture.cache());
        let connection = Connection::open(&database).unwrap();
        let definition: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='document_search'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(definition.contains("fts5") && definition.contains("trigram"));
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM document_search WHERE document_search MATCH '\"needle\"'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            3
        );
    }

    #[test]
    fn missing_fts_table_rebuilds_from_cached_content_without_false_empty_results() {
        let fixture = Fixture::new("fts-repair");
        fs::write(fixture.root().join("note.md"), "Title\nNeedle preserved").unwrap();
        assert_eq!(fixture.scan("needle").rows.len(), 1);
        let database = cache_path(&fixture.root(), &fixture.cache());
        Connection::open(&database)
            .unwrap()
            .execute_batch("DROP TABLE document_search")
            .unwrap();
        let repaired = fixture.scan("needle");
        assert!(repaired.index_error.is_none());
        assert!(repaired.metrics.fts_used);
        assert_eq!(repaired.metrics.read_files, 0);
        assert_eq!(repaired.rows.len(), 1);
    }

    fn scan_update_policy(root: &Path, cache: &Path, query: &str, optimized: bool) -> Snapshot {
        indexed_with_update_policy(
            root,
            None,
            cache,
            query,
            Arc::new(AtomicBool::new(false)),
            "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;",
            optimized,
        )
        .unwrap()
    }

    fn trigger_definition(connection: &Connection) -> String {
        connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='document_update'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn assert_fts_integrity(connection: &Connection) {
        connection
            .execute(
                "INSERT INTO document_search(document_search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn metadata_and_case_updates_keep_exact_fts_and_versions() {
        let f = Fixture::new("conditional-update");
        let root = f.root();
        let original = f.cache().join("original");
        let candidate = f.cache().join("candidate");
        for (name, body) in [
            (
                "touch.md",
                "# Touched
needle stable",
            ),
            (
                "case.md",
                "# UPPER TITLE
NEEDLE",
            ),
            (
                "edit.md",
                "# Disappearing
needle",
            ),
            (
                "remove.md",
                "# Removed
needle",
            ),
            (
                "unicode.md",
                "# Unicode
K İ needle",
            ),
        ] {
            fs::write(root.join(name), body).unwrap();
        }
        let a = scan_update_policy(&root, &original, "needle", false);
        let b = scan_update_policy(&root, &candidate, "needle", false);
        assert_eq!(a.rows, b.rows);
        assert_eq!(a.versions, b.versions);
        let db = Connection::open(cache_path(&root, &candidate)).unwrap();
        assert_eq!(trigger_definition(&db), LEGACY_UPDATE_TRIGGER);
        drop(db);
        let old_body = fs::read(root.join("touch.md")).unwrap();
        File::open(root.join("touch.md"))
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(12345)))
            .unwrap();
        fs::write(
            root.join("case.md"),
            "# upper title
needle",
        )
        .unwrap();
        fs::write(
            root.join("edit.md"),
            "# Changed
otherbody",
        )
        .unwrap();
        fs::remove_file(root.join("remove.md")).unwrap();
        fs::write(
            root.join("new.md"),
            "# New
needle",
        )
        .unwrap();
        let a = scan_update_policy(&root, &original, "needle", false);
        let b = scan_update_policy(&root, &candidate, "needle", true);
        assert_eq!(a.rows, b.rows);
        assert_eq!(a.versions, b.versions);
        assert_eq!(a.metrics.read_files, 4);
        assert_eq!(a.metrics.read_files, b.metrics.read_files);
        assert_eq!(b.rows.len(), 4);
        assert!(
            b.rows
                .iter()
                .any(|(path, title)| path.ends_with("case.md") && title == "# upper title")
        );
        assert_eq!(fs::read(root.join("touch.md")).unwrap(), old_body);
        let db = Connection::open(cache_path(&root, &candidate)).unwrap();
        assert_eq!(trigger_definition(&db), UPDATE_TRIGGER);
        assert_fts_integrity(&db);
        drop(db);
        for q in [
            "needle",
            "otherbody",
            "disappearing",
            "removed",
            "upper title",
            "K",
            "i",
            "",
            "tag:work",
        ] {
            let a = scan_update_policy(&root, &original, q, false);
            let b = scan_update_policy(&root, &candidate, q, true);
            assert_eq!(a.rows, b.rows, "{q}");
            assert_eq!(a.versions, b.versions, "{q}");
            assert_eq!(b.metrics.read_files, 0);
        }
    }

    #[test]
    fn update_trigger_migration_is_transactional_and_exact() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        assert_eq!(trigger_definition(&db), LEGACY_UPDATE_TRIGGER);
        {
            let tx = db.transaction().unwrap();
            upgrade_document_update_trigger(&tx).unwrap();
            assert_eq!(trigger_definition(&tx), UPDATE_TRIGGER);
            // Rollback must preserve the known original trigger.
        }
        assert_eq!(trigger_definition(&db), LEGACY_UPDATE_TRIGGER);
        let tx = db.transaction().unwrap();
        upgrade_document_update_trigger(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(trigger_definition(&db), UPDATE_TRIGGER);
        upgrade_document_update_trigger(&db).unwrap();
        assert_eq!(trigger_definition(&db), UPDATE_TRIGGER);
        // Preserve the external-content rowid contract even for a direct
        // SQL id update (not used by the current production upsert).
        db.execute_batch(
            "INSERT INTO documents VALUES(1,X'61','stamp','title','needle','needle',0,0);",
        )
        .unwrap();
        let changes = db.total_changes();
        db.execute("UPDATE documents SET stamp='newstamp',title='TITLE',body='NEEDLE',modified=1 WHERE id=1", []).unwrap();
        assert_eq!(
            db.total_changes() - changes,
            1,
            "metadata and case-only edits must not write FTS shadow rows"
        );
        assert_fts_integrity(&db);
        db.execute("UPDATE documents SET id=2 WHERE id=1", [])
            .unwrap();
        assert_fts_integrity(&db);
        assert_eq!(
            db.query_row(
                "SELECT rowid FROM document_search WHERE document_search MATCH 'needle'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        db.execute_batch("DROP TRIGGER document_update; CREATE TRIGGER document_update AFTER UPDATE ON documents BEGIN SELECT 1; END;").unwrap();
        let unknown = trigger_definition(&db);
        upgrade_document_update_trigger(&db).unwrap();
        assert_eq!(trigger_definition(&db), unknown);
    }

    #[test]
    #[ignore = "paired actual metadata refresh with legacy versus conditional FTS writes"]
    fn benchmark_metadata_only_fts_refresh() {
        for (count, repeats) in [(512, 24), (2048, 24)] {
            let f = Fixture::new("metadata-refresh");
            let root = f.root();
            let old = f.cache().join("old");
            let new = f.cache().join("new");
            let control = f.cache().join("control");
            for n in 0..count {
                let title = format!(
                    "# Note {n:04}
"
                );
                let body = format!(
                    "{title}{}
{}",
                    if n % 32 == 0 { "needle" } else { "ordinary" },
                    "Stable text 中文 with punctuation and repeated words.
"
                    .repeat(repeats)
                );
                fs::write(root.join(format!("{n:04}.md")), body).unwrap();
            }
            let query = "needle";
            let a = scan_update_policy(&root, &old, query, false);
            let b = scan_update_policy(&root, &new, query, true);
            let c = scan_update_policy(&root, &control, query, false);
            assert_eq!(a.rows, b.rows);
            assert_eq!(a.rows, c.rows);
            assert_eq!(a.versions, b.versions);
            assert_eq!(a.versions, c.versions);
            assert_eq!(a.rows.len(), count / 32);
            let touch = |step: u64| {
                for n in 0..count {
                    File::open(root.join(format!("{n:04}.md")))
                        .unwrap()
                        .set_times(fs::FileTimes::new().set_modified(
                            UNIX_EPOCH + Duration::from_secs(1700000000 + step * 100000 + n as u64),
                        ))
                        .unwrap();
                }
            };
            let run = |dir: &Path, optimized: bool| {
                let start = Instant::now();
                let s = scan_update_policy(&root, dir, query, optimized);
                let ms = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(s.metrics.read_files, count);
                assert_eq!(s.metrics.observed, count);
                assert_eq!(s.metrics.reused, 0);
                assert_eq!(s.rows.len(), count / 32);
                (ms, s)
            };
            for rep in 0..14 {
                touch(2 * rep + 1);
                let ((am, a), (bm, b)) = if rep % 2 == 0 {
                    (run(&old, false), run(&new, true))
                } else {
                    let b = run(&new, true);
                    (run(&old, false), b)
                };
                assert_eq!(a.rows, b.rows);
                assert_eq!(a.versions, b.versions);
                println!("NOTES_METADATA_AB {count},{rep},{am:.6},{bm:.6}");
                if rep < 6 {
                    // Bring the legacy A/A control to the same source revision,
                    // outside the measurement; then touch all paths once more.
                    let (_, c) = run(&control, false);
                    assert_eq!(c.rows, a.rows);
                    assert_eq!(c.versions, a.versions);
                    touch(2 * rep + 2);
                    let ((am, a), (cm, c)) = if rep % 2 == 0 {
                        (run(&old, false), run(&control, false))
                    } else {
                        let c = run(&control, false);
                        (run(&old, false), c)
                    };
                    assert_eq!(a.rows, c.rows);
                    assert_eq!(a.versions, c.versions);
                    println!("NOTES_METADATA_AA {count},{rep},{am:.6},{cm:.6}");
                    let (_, b) = run(&new, true);
                    assert_eq!(b.rows, a.rows);
                    assert_eq!(b.versions, a.versions);
                }
            }
            for cache in [&old, &new, &control] {
                let db = Connection::open(cache_path(&root, cache)).unwrap();
                assert_fts_integrity(&db);
            }
        }
    }

    #[test]
    fn restart_reuses_unchanged_content_and_reconciles_edit_rename_delete_and_cancel() {
        let fixture = Fixture::new("incremental");
        let first = fixture.root().join("first.md");
        let second = fixture.root().join("second.md");
        fs::write(&first, "Target1\nneedle").unwrap();
        fs::write(&second, "Second\nbeta").unwrap();
        assert!(
            scan(
                &fixture.root(),
                &fixture.cache(),
                "needle",
                Arc::new(AtomicBool::new(true))
            )
            .is_err()
        );
        let initial = fixture.scan("needle");
        assert!(
            initial.index_error.is_none(),
            "cancelled first initialization must remain recoverable"
        );
        assert_eq!(initial.metrics.read_files, 2);
        let warm = fixture.scan("needle");
        assert_eq!(warm.metrics.read_files, 0);
        assert_eq!(warm.metrics.reused, 2);
        let modified = first.metadata().unwrap().modified().unwrap();
        fs::write(&first, "Target2\nneedle").unwrap();
        File::open(&first)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let changed = fixture.scan("target2");
        assert_eq!(changed.metrics.read_files, 1);
        assert_eq!(changed.rows[0].1, "Target2");
        let renamed = fixture.root().join("renamed.md");
        fs::rename(&first, &renamed).unwrap();
        assert_eq!(fixture.scan("needle").rows[0].0, renamed);
        fs::remove_file(&second).unwrap();
        assert!(fixture.scan("beta").rows.is_empty());
        let cancel = Arc::new(AtomicBool::new(true));
        assert!(scan(&fixture.root(), &fixture.cache(), "needle", cancel).is_err());
        assert_eq!(fixture.scan("needle").metrics.read_files, 0);
        let connection = Connection::open(cache_path(&fixture.root(), &fixture.cache())).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM documents", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn cache_conflicts_and_corruption_fall_back_without_touching_source_or_foreign_files() {
        let fixture = Fixture::new("cache-guard");
        fs::write(fixture.root().join("note.md"), "Local needle").unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(fixture.cache())
            .unwrap();
        let outside = fixture.0.join("foreign.sqlite3");
        fs::write(&outside, "foreign data preserved").unwrap();
        let database = cache_path(&fixture.root(), &fixture.cache());
        std::os::unix::fs::symlink(&outside, &database).unwrap();
        let fallback = fixture.scan("needle");
        assert!(fallback.index_error.is_some());
        assert_eq!(fallback.rows.len(), 1);
        assert_eq!(
            fs::read_to_string(&outside).unwrap(),
            "foreign data preserved"
        );
        assert!(database.is_symlink());
        fs::remove_file(&database).unwrap();
        let normal = fixture.scan("needle");
        assert!(normal.index_error.is_none());
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
        OpenOptions::new()
            .write(true)
            .open(&database)
            .unwrap()
            .write_all(b"damaged header")
            .unwrap();
        let corrupt = fixture.scan("needle");
        assert!(corrupt.index_error.is_some());
        assert_eq!(corrupt.rows, normal.rows);
    }

    #[test]
    fn empty_listing_preserves_order_witnesses_and_rejects_replacement() {
        let fixture = Fixture::new("empty-listing");
        let root = fixture.root();
        let cache = fixture.cache();
        for (name, title) in [("b.md", "B"), ("a.md", "A"), ("c.md", "C")] {
            fs::write(
                root.join(name),
                format!("{title}\n{}", "long body İ 中文".repeat(2000)),
            )
            .unwrap();
        }
        let initial = fixture.scan("");
        assert_eq!(initial.rows.len(), 3);
        let db = Connection::open(cache_path(&root, &cache)).unwrap();
        let compare = || {
            let mut baseline = Snapshot::empty(initial.root_identity);
            let mut candidate = Snapshot::empty(initial.root_identity);
            let cancel = AtomicBool::new(false);
            query_snapshot_impl(&db, &root, "", &cancel, None, &mut baseline, true).unwrap();
            query_snapshot(&db, &root, "", &cancel, None, &mut candidate).unwrap();
            assert_eq!(baseline.rows, candidate.rows);
            assert_eq!(baseline.versions, candidate.versions);
            candidate
        };
        assert_eq!(compare().rows, initial.rows);
        let stale = root.join("a.md");
        fs::rename(&stale, fixture.0.join("old.md")).unwrap();
        fs::copy(fixture.0.join("old.md"), &stale).unwrap();
        let after = compare();
        assert_eq!(after.rows.len(), 2);
        assert!(!after.versions.contains_key(&stale));
        let cancelled = AtomicBool::new(true);
        assert!(
            query_snapshot(
                &db,
                &root,
                "",
                &cancelled,
                None,
                &mut Snapshot::empty(initial.root_identity)
            )
            .is_err()
        );
    }

    #[test]
    fn narrow_sort_preserves_broad_order_versions_and_stale_rejection() {
        let fixture = Fixture::new("narrow-sort-exact");
        let root = fixture.root();
        let cache = fixture.cache();
        for index in 0..1030 {
            let text = if index == 0 {
                "unique needle"
            } else {
                "ordinary"
            };
            fs::write(
                root.join(format!("{index:04}.md")),
                format!(
                    "Notebook {index} 中文 {text}\n{}\n<!-- jwm-tags: work -->\n",
                    "public note text ".repeat(256)
                ),
            )
            .unwrap();
        }
        let initial = fixture.scan("");
        assert_eq!(initial.rows.len(), 1030);
        assert_eq!(initial.metrics.large_documents, 1030);
        let db = Connection::open(cache_path(&root, &cache)).unwrap();
        for ordered in [false, true] {
            if ordered {
                db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
            }
            for query in [
                "notebook",
                "中文",
                "tag:work",
                "unique needle",
                "absentword",
            ] {
                let mut old = Snapshot::empty(initial.root_identity);
                let mut new = Snapshot::empty(initial.root_identity);
                new.metrics.large_documents = initial.metrics.large_documents;
                let cancel = AtomicBool::new(false);
                query_snapshot_impl(&db, &root, query, &cancel, None, &mut old, true).unwrap();
                query_snapshot(&db, &root, query, &cancel, None, &mut new).unwrap();
                assert_eq!(old.rows, new.rows, "{query}");
                assert_eq!(old.versions, new.versions, "{query}");
                assert_eq!(old.metrics.fts_used, new.metrics.fts_used);
                if query == "notebook" {
                    assert_eq!(new.rows.len(), 1030);
                }
            }
        }
        let replaced = root.join("0000.md");
        fs::rename(&replaced, fixture.0.join("old.md")).unwrap();
        fs::copy(fixture.0.join("old.md"), &replaced).unwrap();
        let mut old = Snapshot::empty(initial.root_identity);
        let mut new = Snapshot::empty(initial.root_identity);
        new.metrics.large_documents = initial.metrics.large_documents;
        let cancel = AtomicBool::new(false);
        query_snapshot_impl(&db, &root, "notebook", &cancel, None, &mut old, true).unwrap();
        query_snapshot(&db, &root, "notebook", &cancel, None, &mut new).unwrap();
        assert_eq!(old.rows, new.rows);
        assert_eq!(old.versions, new.versions);
        assert_eq!(new.rows.len(), 1029);
        assert!(!new.versions.contains_key(&replaced));
        let cancelled = AtomicBool::new(true);
        assert!(
            query_snapshot(
                &db,
                &root,
                "notebook",
                &cancelled,
                None,
                &mut Snapshot::empty(initial.root_identity)
            )
            .is_err()
        );
    }

    #[test]
    #[ignore = "paired real SQLite Notes query-stage benchmark"]
    fn benchmark_narrow_sort_broad_notes() {
        for (count, repeats) in [(2048, 1024), (8192, 4)] {
            let fixture = Fixture::new("narrow-sort");
            let root = fixture.root();
            let cache = fixture.cache();
            let body =
                "Long notebook paragraph, punctuation, 中文 and repeated words.\n".repeat(repeats);
            for index in 0..count {
                fs::write(
                    root.join(format!("{index:04}.md")),
                    format!("Notebook {index}\n{body}\n<!-- jwm-tags: work -->\n"),
                )
                .unwrap();
            }
            let initial = fixture.scan("");
            assert!(initial.index_error.is_none());
            assert_eq!(initial.rows.len(), count);
            assert_eq!(
                initial.metrics.large_documents,
                if repeats == 1024 { count } else { 0 }
            );
            let db = Connection::open(cache_path(&root, &cache)).unwrap();
            db.execute_batch("PRAGMA cache_size=-8192; PRAGMA temp_store=FILE;")
                .unwrap();
            let run = |query, legacy| {
                let mut snapshot = Snapshot::empty(initial.root_identity);
                snapshot.metrics.large_documents = initial.metrics.large_documents;
                let started = Instant::now();
                query_snapshot_impl(
                    &db,
                    &root,
                    query,
                    &AtomicBool::new(false),
                    None,
                    &mut snapshot,
                    legacy,
                )
                .unwrap();
                (started.elapsed().as_secs_f64() * 1000., snapshot)
            };
            for ordered in [false, true] {
                if ordered {
                    db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
                }
                assert_eq!(preview_order_available(&db).unwrap(), ordered);
                for query in [
                    "notebook",
                    "notebook 17",
                    "中文",
                    "a",
                    "tag:work",
                    "absentword",
                ] {
                    let reference = run(query, true).1;
                    for control in [false, true] {
                        for pair in 0..if control { 6 } else { 14 } {
                            let (old, new) = if pair % 2 == 0 {
                                (run(query, true), run(query, control))
                            } else {
                                let new = run(query, control);
                                (run(query, true), new)
                            };
                            for snapshot in [&old.1, &new.1] {
                                assert_eq!(snapshot.rows, reference.rows);
                                assert_eq!(snapshot.versions, reference.versions);
                            }
                            println!(
                                "NARROW_SORT,{count},{repeats},{ordered},{query},{control},{pair},{},{},{}",
                                old.0,
                                new.0,
                                reference.rows.len()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired actual indexed query-stage benchmark with long note bodies"]
    fn benchmark_empty_list_without_body_materialization() {
        let fixture = Fixture::new("empty-list-benchmark");
        let root = fixture.root();
        let cache = fixture.cache();
        let count = 2048;
        let body = "Long notebook paragraph, punctuation, 中文 and repeated words.\n".repeat(1024);
        for index in 0..count {
            fs::write(
                root.join(format!("{index:04}.md")),
                format!("Notebook {index}\n{body}"),
            )
            .unwrap();
        }
        let initial = fixture.scan("");
        assert!(initial.index_error.is_none());
        assert_eq!(initial.rows.len(), count);
        let db = Connection::open(cache_path(&root, &cache)).unwrap();
        db.execute_batch("PRAGMA cache_size=-8192; PRAGMA temp_store=FILE;")
            .unwrap();
        let run = |legacy| {
            let mut snapshot = Snapshot::empty(initial.root_identity);
            let started = Instant::now();
            query_snapshot_impl(
                &db,
                &root,
                "",
                &AtomicBool::new(false),
                None,
                &mut snapshot,
                legacy,
            )
            .unwrap();
            let elapsed = started.elapsed().as_secs_f64() * 1000.;
            assert_eq!(snapshot.rows, initial.rows);
            assert_eq!(snapshot.versions, initial.versions);
            elapsed
        };
        for ordered in [false, true] {
            if ordered {
                db.execute_batch(PREVIEW_ORDER_DDL).unwrap();
            }
            assert_eq!(preview_order_available(&db).unwrap(), ordered);
            for legacy in [true, false, false, true] {
                run(legacy);
            }
            let mut samples = Vec::new();
            for pair in 0..12 {
                let (old, new) = if pair % 2 == 0 {
                    (run(true), run(false))
                } else {
                    let new = run(false);
                    (run(true), new)
                };
                samples.push((old, new));
            }
            println!(
                "EMPTY_LIST_BODY_BENCH {}",
                serde_json::json!({
                    "rows":count, "body_bytes":body.len(), "order_index":ordered, "samples_ms":samples,
                    "boundary":"same database, sorted query through exact opened path/stamp verification; excludes reconciliation and GUI",
                })
            );
        }
    }

    #[test]
    fn descriptor_relative_open_matches_procfs_and_rejects_invalid_members() {
        use std::io::Read;
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let fixture = Fixture::new("openat-exact");
        let root = fixture.root();
        let nested = root.join("中 nested");
        fs::create_dir(&nested).unwrap();
        let raw = nested.join(std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec()));
        fs::write(&raw, "exact bytes").unwrap();
        fs::write(root.join("first.md"), "first").unwrap();
        symlink(&raw, root.join("link.md")).unwrap();
        symlink(&nested, root.join("link-dir")).unwrap();
        fs::write(fixture.0.join("outside.md"), "outside").unwrap();
        symlink(fixture.0.join("outside.md"), root.join("outside-link.md")).unwrap();
        let fifo = root.join("fifo.md");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let identity = FileVersion::from(&directory(&root).unwrap().metadata().unwrap()).identity();
        for path in [
            &raw,
            &root.join("first.md"),
            &root.join("中 nested/./raw-\u{fffd}.md"),
            &root,
            &root.join("link.md"),
            &root.join("outside-link.md"),
            &root.join("link-dir").join(raw.file_name().unwrap()),
            &root.join("fifo.md"),
            &root.join("missing.md"),
            &root.join("first.md/child"),
            &root.join("../notes/first.md"),
            &fixture.0.join("outside.md"),
            &root.join(std::ffi::OsString::from_vec(b"nul\0.md".to_vec())),
        ] {
            let before = open_member_from_procfs(&root, identity, path, directory(&root).unwrap());
            let after = open_member(&root, identity, path);
            assert_eq!(before.is_ok(), after.is_ok(), "{path:?}");
            if let (Ok(mut before), Ok(mut after)) = (before, after) {
                assert_eq!(
                    FileVersion::from(&before.metadata().unwrap()),
                    FileVersion::from(&after.metadata().unwrap())
                );
                let mut a = Vec::new();
                let mut b = Vec::new();
                before.read_to_end(&mut a).unwrap();
                after.read_to_end(&mut b).unwrap();
                assert_eq!(a, b);
                let fd_flags = unsafe { libc::fcntl(after.as_raw_fd(), libc::F_GETFD) };
                let status_flags = unsafe { libc::fcntl(after.as_raw_fd(), libc::F_GETFL) };
                assert!(fd_flags >= 0 && fd_flags & libc::FD_CLOEXEC != 0);
                assert!(status_flags >= 0 && status_flags & libc::O_NONBLOCK != 0);
                assert_eq!(status_flags & libc::O_ACCMODE, libc::O_RDONLY);
            }
        }
        let held = directory(&root).unwrap();
        let (held_fresh, held_metadata) = directory_with_metadata(&root).unwrap();
        let (held_nested, nested_metadata) = directory_with_metadata(&root).unwrap();
        fs::rename(&root, fixture.0.join("retired")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join("first.md"), "replacement").unwrap();
        assert!(open_member(&root, identity, &root.join("first.md")).is_err());
        assert!(open_member_from(&root, identity, &root.join("first.md"), held).is_err());
        // Even a captured correct identity from the original descriptor
        // cannot bypass the post-open named-root check.
        let replaced = "笔记目录在搜索期间已被替换，请重试。";
        assert_eq!(
            open_member_with_root_metadata(
                &root,
                identity,
                &root.join("first.md"),
                held_fresh,
                &held_metadata
            )
            .unwrap_err(),
            replaced
        );
        assert_eq!(
            open_member_with_root_metadata(&root, identity, &raw, held_nested, &nested_metadata)
                .unwrap_err(),
            replaced
        );
    }

    #[test]
    fn nested_openat2_preserves_component_witnesses() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let fixture = Fixture::new("openat2-exact");
        let root = fixture.root();
        let sub = root.join("中/sub");
        fs::create_dir_all(&sub).unwrap();
        let raw = sub.join(std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec()));
        fs::write(&raw, "exact").unwrap();
        symlink(&raw, sub.join("alias.md")).unwrap();
        symlink(&sub, root.join("link")).unwrap();
        let fifo = sub.join("fifo.md");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let identity = FileVersion::from(&directory(&root).unwrap().metadata().unwrap()).identity();
        for path in [
            raw.clone(),
            sub.join("alias.md"),
            root.join("link").join(raw.file_name().unwrap()),
            fifo,
            sub.join("missing.md"),
            sub.clone(),
            sub.join("../sub").join(raw.file_name().unwrap()),
            sub.join(std::ffi::OsString::from_vec(b"nul\0.md".to_vec())),
        ] {
            let relative = path.strip_prefix(&root).unwrap();
            let a = open_member_components(&root, identity, relative, directory(&root).unwrap());
            let b = open_member(&root, identity, &path);
            assert_eq!(a.is_ok(), b.is_ok(), "{path:?}");
            if let (Ok(a), Ok(b)) = (a, b) {
                assert_eq!(
                    FileVersion::from(&a.metadata().unwrap()),
                    FileVersion::from(&b.metadata().unwrap())
                );
            }
        }
        let parent = directory(&root).unwrap();
        let relative = raw.strip_prefix(&root).unwrap();
        // If supported, the fast route itself is exercised, not just the
        // compatibility fallback. A kernel without openat2 is still valid.
        if let Some(file) = open_nested_member(&parent, relative).unwrap() {
            assert_eq!(
                FileVersion::from(&file.metadata().unwrap()),
                FileVersion::from(&fs::metadata(&raw).unwrap())
            );
            let fd_flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
            let status_flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
            assert!(fd_flags >= 0 && fd_flags & libc::FD_CLOEXEC != 0);
            assert!(status_flags >= 0 && status_flags & libc::O_NONBLOCK != 0);
            assert_eq!(status_flags & libc::O_ACCMODE, libc::O_RDONLY);
            println!("NOTES_OPENAT2_NATIVE=1");
        } else {
            println!("NOTES_OPENAT2_NATIVE=0");
        }
        for spelling in ["plain.md", "a/./b.md", "a//b.md", "a/../b.md", "a/b.md/"] {
            assert!(
                open_nested_member(&parent, Path::new(spelling))
                    .unwrap()
                    .is_none()
            );
        }
        let oversized = "a/".repeat(1025) + "x.md";
        assert!(
            open_nested_member(&parent, Path::new(&oversized))
                .unwrap()
                .is_none()
        );
        fs::rename(&root, fixture.0.join("retired")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(open_member_from(&root, identity, &raw, parent).is_err());
    }

    #[test]
    #[ignore = "paired opened-path verification, not GUI or complete search latency"]
    fn benchmark_descriptor_relative_member_open() {
        let fixture = Fixture::new("openat-bench");
        let root = fixture.root();
        let identity = FileVersion::from(&directory(&root).unwrap().metadata().unwrap()).identity();
        for depth in [0, 2, 4] {
            let mut paths = Vec::new();
            for i in 0..10_000 {
                let mut path = root.clone();
                for level in 0..depth {
                    path.push(format!("dir-{level}-{}", i / 100));
                }
                fs::create_dir_all(&path).unwrap();
                path.push(format!("note-{depth}-{i:05}.md"));
                fs::write(&path, "# Exact\nneedle").unwrap();
                paths.push(path);
            }
            let expected: Vec<_> = paths
                .iter()
                .map(|p| FileVersion::from(&fs::metadata(p).unwrap()))
                .collect();
            for aa in [false, true] {
                for trial in 0..if aa { 6 } else { 14 } {
                    let mut ms = [0.; 2];
                    for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        let old = arm == 0 || aa;
                        let start = Instant::now();
                        let actual = paths
                            .iter()
                            .map(|p| {
                                let file = if old {
                                    open_member_from_procfs(
                                        &root,
                                        identity,
                                        p,
                                        directory(&root).unwrap(),
                                    )
                                } else {
                                    open_member(&root, identity, p)
                                }
                                .unwrap();
                                FileVersion::from(&file.metadata().unwrap())
                            })
                            .collect::<Vec<_>>();
                        ms[arm] = start.elapsed().as_secs_f64() * 1000.;
                        assert_eq!(actual, expected);
                    }
                    println!(
                        "NOTES_OPEN_PAIR {depth},{aa},{trial},{:.6},{:.6}",
                        ms[0], ms[1]
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "paired fresh-root descriptor and current search, not GUI timing"]
    fn benchmark_fresh_root_stat_reuse() {
        for depth in [0, 4] {
            let fixture = Fixture::new("fresh-root-stat");
            let root = fixture.root();
            let mut directory_path = root.clone();
            for level in 0..depth {
                directory_path.push(format!("目录-{level}"));
            }
            fs::create_dir_all(&directory_path).unwrap();
            for index in 0..10_000 {
                fs::write(
                    directory_path.join(format!("{:05}.md", index * 7919 % 10_000)),
                    format!(
                        "# Note {index}\nallnotes {}\n",
                        if index % 10 == 0 {
                            "sparsematch"
                        } else {
                            "ordinary"
                        }
                    ),
                )
                .unwrap();
            }
            let cache = fixture.cache();
            let initial = fixture.scan("");
            assert!(initial.index_error.is_none());
            assert_eq!(initial.rows.len(), 10_000);
            let db = Connection::open(cache_path(&root, &cache)).unwrap();
            db.execute_batch("PRAGMA cache_size=-8192; PRAGMA temp_store=FILE;")
                .unwrap();
            let run = |query: &str, old: bool| {
                DOUBLE_ROOT_STAT_BASELINE.set(old);
                let start = Instant::now();
                let mut snapshot = Snapshot::empty(initial.root_identity);
                query_snapshot(
                    &db,
                    &root,
                    query,
                    &AtomicBool::new(false),
                    None,
                    &mut snapshot,
                )
                .unwrap();
                DOUBLE_ROOT_STAT_BASELINE.set(false);
                (start.elapsed().as_secs_f64() * 1000., snapshot)
            };
            for (query, expected) in [("allnotes", 10_000), ("sparsematch", 1_000)] {
                let reference = run(query, true).1;
                assert_eq!(reference.rows.len(), expected);
                for aa in [true, false] {
                    for trial in 0..if aa { 4 } else { 12 } {
                        let (old, new) = if trial % 2 == 0 {
                            (run(query, true), run(query, aa))
                        } else {
                            let new = run(query, aa);
                            (run(query, true), new)
                        };
                        for snap in [&old.1, &new.1] {
                            assert_eq!(snap.rows, reference.rows);
                            assert_eq!(snap.versions, reference.versions);
                        }
                        println!(
                            "ROOT_STAT_PAIR,{depth},{query},{aa},{trial},{:.6},{:.6}",
                            old.0, new.0
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "paired opened-path verification, not GUI or complete search latency"]
    fn benchmark_nested_openat2() {
        let fixture = Fixture::new("openat-bench");
        let root = fixture.root();
        let identity = FileVersion::from(&directory(&root).unwrap().metadata().unwrap()).identity();
        for depth in [0, 2, 8] {
            let mut paths = Vec::new();
            for i in 0..10_000 {
                let mut path = root.clone();
                for level in 0..depth {
                    path.push(format!("dir-{level}-{}", i / 100));
                }
                fs::create_dir_all(&path).unwrap();
                path.push(format!("note-{depth}-{i:05}.md"));
                fs::write(&path, "# Exact\nneedle").unwrap();
                paths.push(path);
            }
            let expected: Vec<_> = paths
                .iter()
                .map(|p| FileVersion::from(&fs::metadata(p).unwrap()))
                .collect();
            for aa in [false, true] {
                for trial in 0..if aa { 6 } else { 14 } {
                    let mut ms = [0.; 2];
                    for arm in if trial % 2 == 0 { [0, 1] } else { [1, 0] } {
                        NESTED_OPEN_BASELINE.set(arm == 0 || aa);
                        let start = Instant::now();
                        let actual = paths
                            .iter()
                            .map(|p| {
                                let file = open_member(&root, identity, p).unwrap();
                                FileVersion::from(&file.metadata().unwrap())
                            })
                            .collect::<Vec<_>>();
                        ms[arm] = start.elapsed().as_secs_f64() * 1000.;
                        NESTED_OPEN_BASELINE.set(false);
                        assert_eq!(actual, expected);
                    }
                    println!(
                        "NOTES_OPENAT2_PAIR {depth},{aa},{trial},{:.6},{:.6}",
                        ms[0], ms[1]
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "paired full indexed scan, actual files and SQLite; not GUI"]
    fn benchmark_nested_openat2_indexed() {
        let fixture = Fixture::new("openat2-indexed");
        let root = fixture.root();
        let mut nested = root.clone();
        for level in 0..8 {
            nested.push(format!("directory-{level}-中文"));
        }
        fs::create_dir_all(&nested).unwrap();
        for i in 0..20_000 {
            fs::write(
                nested.join(format!("{:05}.md", i * 7919 % 20_000)),
                format!(
                    "# Note {i}\nallnotes {}\n",
                    if i % 10 == 0 {
                        "sparsematch"
                    } else {
                        "ordinary"
                    }
                ),
            )
            .unwrap();
        }
        let cache = fixture.cache().join("shared");
        let run = |cache: &Path, query: &str, old| {
            NESTED_OPEN_BASELINE.set(old);
            let _phases = PhaseGuard::enable();
            let start = Instant::now();
            let value = indexed_with_observed_layout(
                &root,
                None,
                cache,
                query,
                Arc::new(AtomicBool::new(false)),
                OBSERVED_ID_DDL,
            )
            .unwrap();
            let ms = start.elapsed().as_secs_f64() * 1000.;
            NESTED_OPEN_BASELINE.set(false);
            assert!(value.index_error.is_none());
            (value, ms)
        };
        let (x, _) = run(&cache, "allnotes", true);
        let (y, _) = run(&cache, "allnotes", false);
        assert_eq!(x.rows, y.rows);
        assert_eq!(x.versions, y.versions);
        for (query, expected) in [("sparsematch", 2000), ("allnotes", 20_000)] {
            for aa in [true, false] {
                for trial in 0..if aa { 4 } else { 12 } {
                    let ((x, xms), (y, yms)) = if trial % 2 == 0 {
                        (run(&cache, query, true), run(&cache, query, aa))
                    } else {
                        let y = run(&cache, query, aa);
                        (run(&cache, query, true), y)
                    };
                    assert_eq!(x.rows.len(), expected);
                    assert_eq!(x.rows, y.rows);
                    assert_eq!(x.versions, y.versions);
                    assert_eq!(x.metrics.observed, 20_000);
                    assert_eq!(x.metrics.observed, y.metrics.observed);
                    assert_eq!(x.metrics.read_files, 0);
                    assert_eq!(y.metrics.read_files, 0);
                    assert!(x.metrics.fts_used && y.metrics.fts_used);
                    println!("NOTES_OPENAT2_INDEXED {query},{aa},{trial},{xms:.6},{yms:.6}");
                }
            }
        }
    }

    #[test]
    fn reused_walk_paths_and_stamp_match_preserve_exact_notes() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let fixture = Fixture::new("walk-paths");
        let root = fixture.root();
        let nested = root.join("一 nested");
        fs::create_dir(&nested).unwrap();
        fs::create_dir(root.join(".hidden")).unwrap();
        let raw = std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec());
        let expected = [
            root.join("first.md"),
            nested.join("second.MD"),
            nested.join(&raw),
            root.join("last.markdown"),
        ];
        for path in &expected {
            fs::write(path, "# Exact\nneedle").unwrap();
        }
        fs::write(root.join(".hidden/ignored.md"), "needle").unwrap();
        fs::write(root.join("ignored.bin"), "needle").unwrap();
        symlink(&expected[0], root.join("link.md")).unwrap();
        let opened = directory(&root).unwrap();
        let mut visited = Vec::new();
        let mut buffer = String::with_capacity(128);
        walk(
            &root,
            &opened,
            0,
            &AtomicBool::new(false),
            &mut |path, anchored, parent, name, metadata| {
                assert_eq!(
                    FileVersion::from(&metadata),
                    FileVersion::from(&fs::symlink_metadata(anchored).unwrap())
                );
                let note = open_walk_note(parent, name, anchored).unwrap();
                assert_eq!(
                    FileVersion::from(&metadata),
                    FileVersion::from(&note.metadata().unwrap())
                );
                stamp_into(&metadata, &mut buffer);
                assert_eq!(buffer, stamp(&metadata));
                visited.push(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        visited.sort();
        let mut expected = expected.to_vec();
        expected.sort();
        assert_eq!(visited, expected);
        let direct = direct(&root, "needle", &AtomicBool::new(false)).unwrap();
        let indexed = fixture.scan("needle");
        assert_eq!(direct.rows, indexed.rows);
        assert_eq!(direct.versions, indexed.versions);
        assert!(indexed.index_error.is_none());
        let reused = fixture.scan("needle");
        assert_eq!(reused.rows, indexed.rows);
        assert_eq!(reused.versions, indexed.versions);
        assert_eq!(reused.metrics.reused, 4);
        assert_eq!(reused.metrics.read_files, 0);
        let db = Connection::open_in_memory().unwrap();
        for expr in [
            "'1:2:3'",
            "'1:2:4'",
            "CAST(X'FF' AS TEXT)",
            "X'4142'",
            "NULL",
            "42",
            "1.5",
        ] {
            let mut stmt = db.prepare(&format!("SELECT {expr}")).unwrap();
            let mut rows = stmt.query([]).unwrap();
            let row = rows.next().unwrap().unwrap();
            let baseline = row
                .get::<_, String>(0)
                .map(|value| value == "1:2:3")
                .map_err(|e| e.to_string());
            assert_eq!(
                stamp_matches(row, 0, "1:2:3").map_err(|e| e.to_string()),
                baseline
            );
        }
    }

    #[test]
    fn direntry_metadata_keeps_pinned_directory_and_no_follow_semantics() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new("direntry-metadata");
        let root = fixture.root();
        let child = root.join("child");
        fs::create_dir(&child).unwrap();
        fs::write(child.join("note.md"), "needle from pinned directory").unwrap();
        symlink("note.md", child.join("alias.md")).unwrap();
        let opened = directory(&child).unwrap();
        let anchored = PathBuf::from(format!("/proc/self/fd/{}", opened.as_raw_fd()));
        let mut entries = fs::read_dir(&anchored)
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.file_name());
        // Replace the original path while the iterator's entries are live.
        // Its metadata must still describe the original directory and
        // must not follow the symlink. The original root verification is
        // responsible for refusing publication after topology changes.
        let moved = root.join("moved");
        fs::rename(&child, &moved).unwrap();
        fs::create_dir(&child).unwrap();
        fs::write(child.join("note.md"), "replacement").unwrap();
        for entry in entries {
            let metadata = entry.metadata().unwrap();
            let reference = fs::symlink_metadata(anchored.join(entry.file_name())).unwrap();
            assert_eq!(FileVersion::from(&metadata), FileVersion::from(&reference));
            if entry.file_name() == "alias.md" {
                assert!(metadata.file_type().is_symlink());
            } else {
                assert_ne!(
                    FileVersion::from(&metadata),
                    FileVersion::from(&fs::metadata(child.join("note.md")).unwrap())
                );
            }
        }
        assert!(
            check_root(
                &child,
                FileVersion::from(&opened.metadata().unwrap()).identity()
            )
            .is_err()
        );
    }

    #[test]
    fn dirfd_note_read_preserves_exact_bytes_flags_and_replacement_rejection() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let fixture = Fixture::new("dirfd-note-read");
        let root = fixture.root();
        let name = std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec());
        let file = root.join(&name);
        fs::write(&file, "# 标题\r\nneedle\n").unwrap();
        let parent = directory(&root).unwrap();
        let anchored = descriptor_path(&parent).join(&name);
        let metadata = fs::symlink_metadata(&file).unwrap();
        PROCFS_NOTE_READ_BASELINE.set(true);
        let baseline = read_note(&parent, &name, &anchored, &metadata).unwrap();
        PROCFS_NOTE_READ_BASELINE.set(false);
        assert_eq!(
            baseline,
            read_note(&parent, &name, &anchored, &metadata).unwrap()
        );
        assert_eq!(baseline.as_deref(), Some("# 标题\r\nneedle\n"));
        let opened = open_walk_note(&parent, &name, &anchored).unwrap();
        let fd = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFD) };
        let flags = unsafe { libc::fcntl(opened.as_raw_fd(), libc::F_GETFL) };
        assert!(fd >= 0 && fd & libc::FD_CLOEXEC != 0);
        assert!(flags >= 0 && flags & libc::O_NONBLOCK != 0);
        assert_eq!(flags & libc::O_ACCMODE, libc::O_RDONLY);
        fs::rename(&file, root.join("original.md")).unwrap();
        fs::write(&file, vec![b'x'; metadata.len() as usize]).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), metadata.len());
        assert!(read_note(&parent, &name, &anchored, &metadata).is_err());
        fs::remove_file(&file).unwrap();
        symlink(root.join("original.md"), &file).unwrap();
        assert!(open_walk_note(&parent, &name, &anchored).is_err());
        fs::remove_file(&file).unwrap();
        let fifo = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(
            read_note(
                &parent,
                &name,
                &anchored,
                &fs::symlink_metadata(&file).unwrap()
            )
            .is_err()
        );
        assert!(open_walk_note(&parent, std::ffi::OsStr::new("../escape.md"), &anchored).is_err());
        fs::remove_file(&file).unwrap();
        fs::write(&file, [0xff, 0xfe]).unwrap();
        assert!(
            read_note(
                &parent,
                &name,
                &anchored,
                &fs::symlink_metadata(&file).unwrap()
            )
            .unwrap()
            .is_none()
        );
        fs::rename(&root, fixture.0.join("retired")).unwrap();
        fs::create_dir(&root).unwrap();
        fs::write(root.join(&name), "different root").unwrap();
        // Both original procfs and dirfd opens stay pinned to the retired directory.
        assert!(
            read_note(
                &parent,
                &name,
                &anchored,
                &fs::symlink_metadata(&anchored).unwrap()
            )
            .unwrap()
            .is_none()
        );
        let id = FileVersion::from(&parent.metadata().unwrap()).identity();
        assert!(check_root(&root, id).is_err());
        println!("NOTES_DIRFD_READ_NATIVE=1");
    }

    #[test]
    #[ignore = "paired direct and new-index Notes body read comparison"]
    fn benchmark_dirfd_note_read() {
        let fixture = Fixture::new("dirfd-body-read-bench");
        let root = fixture.root();
        let count = 10_000;
        for i in 0..count {
            let sub = root.join(format!("group-{}", i % 8));
            fs::create_dir_all(&sub).unwrap();
            fs::write(
                sub.join(format!("note-{:05}.md", i * 7919 % count)),
                format!(
                    "# Title {i}\n{} {}",
                    if i % 100 == 0 { "needle" } else { "ordinary" },
                    "中文 abc ".repeat(12)
                ),
            )
            .unwrap();
        }
        let run = |baseline, cache: Option<&Path>| {
            PROCFS_NOTE_READ_BASELINE.set(baseline);
            let start = Instant::now();
            let snap = match cache {
                Some(cache) => indexed_with_observed_layout(
                    &root,
                    None,
                    cache,
                    "needle",
                    Arc::new(AtomicBool::new(false)),
                    OBSERVED_ID_DDL,
                )
                .unwrap(),
                None => direct(&root, "needle", &AtomicBool::new(false)).unwrap(),
            };
            let elapsed = start.elapsed().as_secs_f64() * 1000.;
            PROCFS_NOTE_READ_BASELINE.set(false);
            assert_eq!(snap.metrics.read_files, count);
            assert_eq!(snap.rows.len(), count / 100);
            assert!(snap.index_error.is_none());
            (snap, elapsed)
        };
        run(true, None);
        run(false, None);
        for mode in ["direct", "cold-index"] {
            for i in 0..if mode == "direct" { 16 } else { 8 } {
                let aa = i < if mode == "direct" { 4 } else { 2 };
                let a = fixture.cache().join(format!("a-{mode}-{i}"));
                let b = fixture.cache().join(format!("b-{mode}-{i}"));
                let ca = (mode == "cold-index").then_some(a.as_path());
                let cb = (mode == "cold-index").then_some(b.as_path());
                let ((x, ta), (y, tb)) = if i % 2 == 0 {
                    (run(true, ca), run(aa, cb))
                } else {
                    let y = run(aa, cb);
                    (run(true, ca), y)
                };
                assert_eq!(x.rows, y.rows);
                assert_eq!(x.versions, y.versions);
                assert_eq!(x.metrics.read_files, y.metrics.read_files);
                assert_eq!(x.metrics.fts_used, y.metrics.fts_used);
                println!("NOTES_DIRFD_READ_PAIR {mode},{aa},{i},{ta:.6},{tb:.6}");
                if let Some(a) = ca {
                    fs::remove_dir_all(a).unwrap();
                }
                if let Some(b) = cb {
                    fs::remove_dir_all(b).unwrap();
                }
            }
        }
    }

    #[test]
    #[ignore = "paired actual indexed Notes scan metadata comparison"]
    fn benchmark_direntry_metadata() {
        let count = 20_000;
        let fixture = Fixture::new("direntry-metadata-bench");
        let root = fixture.root();
        let mut nested = root.clone();
        for depth in 0..8 {
            nested.push(format!("long-directory-{depth:02}-0123456789abcdef"));
        }
        fs::create_dir_all(&nested).unwrap();
        let paths: Vec<_> = (0..count)
            .map(|i| nested.join(format!("{:05}-测试.md", i * 7919 % count)))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            fs::write(
                path,
                format!(
                    "# Title {i}\n{} body",
                    if i % 10 == 0 { "needle" } else { "ordinary" }
                ),
            )
            .unwrap();
        }
        let a = fixture.cache().join("a");
        let b = fixture.cache().join("b");
        let aa = std::env::var_os("JWM_NOTES_METADATA_AA").is_some();
        let run = |cache: &Path, baseline| {
            PATH_METADATA_BASELINE.set(baseline);
            let _phases = PhaseGuard::enable();
            let start = Instant::now();
            let snapshot = indexed_with_observed_layout(
                &root,
                None,
                cache,
                "needle",
                Arc::new(AtomicBool::new(false)),
                OBSERVED_ID_DDL,
            )
            .unwrap();
            let elapsed = start.elapsed();
            PATH_METADATA_BASELINE.set(false);
            assert!(snapshot.index_error.is_none());
            (snapshot, elapsed)
        };
        let (first, _) = run(&a, true);
        let (second, _) = run(&b, aa);
        assert_eq!(first.rows, second.rows);
        assert_eq!(first.versions, second.versions);
        for mode in ["warm", "sparse"] {
            for trial in 0..6 {
                if mode == "sparse" {
                    for i in 0..8 {
                        let index = trial * 16 + i;
                        fs::write(
                            &paths[index],
                            format!("# Changed {trial}-{i}\nneedle replacement"),
                        )
                        .unwrap();
                        fs::remove_file(&paths[trial * 16 + 8 + i]).unwrap();
                        fs::write(nested.join(format!("new-{trial}-{i}.md")), "new needle")
                            .unwrap();
                    }
                }
                let ((a, ta), (b, tb)) = if trial % 2 == 0 {
                    (run(&a, true), run(&b, aa))
                } else {
                    let right = run(&b, aa);
                    (run(&a, true), right)
                };
                assert_eq!(a.rows, b.rows);
                assert_eq!(a.versions, b.versions);
                assert_eq!(a.metrics.observed, count);
                assert_eq!(a.metrics.observed, b.metrics.observed);
                assert_eq!(a.metrics.reused, b.metrics.reused);
                assert_eq!(a.metrics.read_files, b.metrics.read_files);
                assert_eq!(a.metrics.read_files, if mode == "warm" { 0 } else { 16 });
                assert!(a.metrics.fts_used && b.metrics.fts_used);
                let ap = a.metrics.phases.as_ref().unwrap();
                let bp = b.metrics.phases.as_ref().unwrap();
                println!(
                    "DIRENTRY_PAIR {mode},{trial},{},{},{},{},{},{},{}",
                    ta.as_secs_f64() * 1000.,
                    tb.as_secs_f64() * 1000.,
                    ap.reconcile.as_secs_f64() * 1000.,
                    bp.reconcile.as_secs_f64() * 1000.,
                    a.metrics.observed,
                    a.metrics.read_files,
                    a.rows.len()
                );
            }
        }
    }

    #[test]
    fn observed_bitmap_extent_handles_holes_bounds_and_duplicates() {
        assert!(ObservedExtent::new(0, 4094).is_none());
        assert!(ObservedExtent::new(i64::MIN, i64::MAX).is_none());
        assert!(ObservedExtent::new(0, 1_250_000).is_none());
        assert!(ObservedExtent::new(20, 10).is_none());
        for first in [i64::MIN, -3000, 0, i64::MAX - 4096] {
            let mut extent = ObservedExtent::new(first, first + 4096).unwrap();
            assert_eq!(extent.words.len(), 65);
            for i in 0..4097 {
                if i % 17 != 0 {
                    assert_eq!(extent.record(first + i), Some(true));
                    assert_eq!(extent.record(first + i), Some(false));
                }
            }
            assert_eq!(
                extent.ids(false).collect::<Vec<_>>(),
                (0..4097)
                    .filter(|i| i % 17 == 0)
                    .map(|i| first + i)
                    .collect::<Vec<_>>()
            );
            assert_eq!(extent.ids(true).count(), extent.seen);
            if first > i64::MIN {
                assert_eq!(extent.record(first - 1), None);
            }
            if first + 4096 < i64::MAX {
                assert_eq!(extent.record(first + 4097), None);
            }
        }
    }

    #[test]
    fn observed_bitmap_matches_full_catalog_across_sparse_and_broad_deletes() {
        let fixture = Fixture::new("observed-bitmap-membership");
        let root = fixture.root();
        for i in 0..4608 {
            fs::write(
                root.join(format!("{i:05}.md")),
                if i % 2 == 0 {
                    "needle even"
                } else {
                    "ordinary odd"
                },
            )
            .unwrap();
        }
        let a = fixture.cache().join("a");
        let b = fixture.cache().join("b");
        let catalog = |cache: &Path| {
            let db = Connection::open(cache_path(&root, cache)).unwrap();
            db.execute(
                "INSERT INTO document_search(document_search,rank) VALUES('integrity-check',1)",
                [],
            )
            .unwrap();
            let mut sql = db.prepare("SELECT id,path,stamp,title,body,normalized,modified,nanos FROM documents ORDER BY id").unwrap();
            sql.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        let compare = |query| {
            let run = |cache: &Path, baseline| {
                OBSERVED_BITMAP_BASELINE.set(baseline);
                indexed_with_observed_layout(
                    &root,
                    None,
                    cache,
                    query,
                    Arc::new(AtomicBool::new(false)),
                    OBSERVED_ID_DDL,
                )
                .unwrap()
            };
            let old = run(&a, true);
            let new = run(&b, false);
            assert_eq!(old.rows, new.rows);
            assert_eq!(old.versions, new.versions);
            assert_eq!(old.metrics.observed, new.metrics.observed);
            assert_eq!(old.metrics.reused, new.metrics.reused);
            assert_eq!(old.metrics.read_files, new.metrics.read_files);
            assert_eq!(catalog(&a), catalog(&b));
            new
        };
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(compare("needle").rows.len(), 2304);
        let original = catalog(&a);
        assert_eq!(compare("needle").metrics.read_files, 0);
        assert_eq!(OBSERVED_BITMAP_DECISION.get(), Some(true));
        // Keep the endpoints alive so the 256 old holes plus the next
        // deletion provably cross the reconstruction threshold.
        let mut matches = 2304;
        for row in &original[100..356] {
            fs::remove_file(PathBuf::from(std::ffi::OsString::from_vec(row.1.clone()))).unwrap();
            matches -= usize::from(row.4.contains("needle"));
        }
        fs::write(root.join("replacement.md"), "needle new").unwrap();
        matches += 1;
        assert_eq!(compare("needle").rows.len(), matches);
        assert_eq!(OBSERVED_BITMAP_DECISION.get(), Some(true));
        let row = &original[356];
        fs::remove_file(PathBuf::from(std::ffi::OsString::from_vec(row.1.clone()))).unwrap();
        matches -= usize::from(row.4.contains("needle"));
        assert_eq!(compare("needle").rows.len(), matches);
        assert_eq!(OBSERVED_BITMAP_DECISION.get(), Some(false));
        assert_eq!(compare("needle").metrics.read_files, 0);
        assert_eq!(compare("").rows.len(), 4352);
        OBSERVED_BITMAP_BASELINE.set(false);
    }

    #[test]
    #[ignore = "matched 100K private seen-ID bookkeeping only"]
    fn benchmark_observed_bitmap_stage() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA temp_store=FILE; CREATE TABLE documents(id INTEGER PRIMARY KEY); WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<100000) INSERT INTO documents SELECT i FROM ids;").unwrap();
        let mut ids = (1_i64..=100_000).collect::<Vec<_>>();
        let mut seed = 0x92345012_u64;
        for i in (1..ids.len()).rev() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            ids.swap(i, seed as usize % (i + 1));
        }
        for missing in [0, 16, 256] {
            let expected = (1..=missing).map(i64::from).collect::<Vec<_>>();
            let measure = |bitmap| {
                db.execute_batch("DROP TABLE IF EXISTS observed;").unwrap();
                let transaction = db.unchecked_transaction().unwrap();
                let t = Instant::now();
                transaction.execute_batch(OBSERVED_ID_DDL).unwrap();
                let result = if bitmap {
                    let (first,last) = transaction.query_row("SELECT (SELECT min(id) FROM documents),(SELECT max(id) FROM documents)", [], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
                    let mut extent = ObservedExtent::new(first, last).unwrap();
                    for id in ids.iter().copied().filter(|id| *id > i64::from(missing)) {
                        assert_eq!(extent.record(id), Some(true));
                    }
                    extent.ids(false).collect::<Vec<_>>()
                } else {
                    let mut insert = transaction
                        .prepare("INSERT INTO observed VALUES(?1)")
                        .unwrap();
                    for id in ids.iter().copied().filter(|id| *id > i64::from(missing)) {
                        insert.execute([id]).unwrap();
                    }
                    let mut stmt = transaction.prepare("SELECT id FROM documents WHERE id NOT IN(SELECT id FROM observed) ORDER BY id").unwrap();
                    stmt.query_map([], |r| r.get::<_, i64>(0))
                        .unwrap()
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .unwrap()
                };
                let elapsed = t.elapsed();
                transaction.rollback().unwrap();
                assert_eq!(result, expected);
                elapsed.as_secs_f64() * 1000.
            };
            for control in [true, false] {
                for trial in 0..12 {
                    let (a, b) = if trial % 2 == 0 {
                        (measure(false), measure(!control))
                    } else {
                        let b = measure(!control);
                        (measure(false), b)
                    };
                    println!("BITMAP_STAGE {missing},{control},{trial},{a},{b}");
                }
            }
        }
    }

    #[test]
    #[ignore = "paired actual indexed Notes bitmap comparison"]
    fn benchmark_observed_bitmap() {
        let count = 20_000;
        let fixture = Fixture::new("observed-bitmap-bench");
        let root = fixture.root();
        let mut nested = root.clone();
        for depth in 0..8 {
            nested.push(format!("long-directory-{depth:02}-0123456789abcdef"));
        }
        fs::create_dir_all(&nested).unwrap();
        let paths: Vec<_> = (0..count)
            .map(|i| nested.join(format!("{:05}-测试.md", i * 7919 % count)))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            fs::write(
                path,
                format!(
                    "# Title {i}\n{} body",
                    if i % 10 == 0 { "needle" } else { "ordinary" }
                ),
            )
            .unwrap();
        }
        let a = fixture.cache().join("a");
        let b = fixture.cache().join("b");
        let aa = std::env::var_os("JWM_NOTES_BITMAP_AA").is_some();
        let run = |cache: &Path, baseline| {
            OBSERVED_BITMAP_BASELINE.set(baseline);
            let _phases = PhaseGuard::enable();
            let start = Instant::now();
            let snapshot = indexed_with_observed_layout(
                &root,
                None,
                cache,
                "needle",
                Arc::new(AtomicBool::new(false)),
                OBSERVED_ID_DDL,
            )
            .unwrap();
            let elapsed = start.elapsed();
            OBSERVED_BITMAP_BASELINE.set(false);
            assert!(snapshot.index_error.is_none());
            (snapshot, elapsed)
        };
        let (first, _) = run(&a, true);
        let (second, _) = run(&b, aa);
        assert_eq!(first.rows, second.rows);
        assert_eq!(first.versions, second.versions);
        for mode in ["warm", "sparse", "broad"] {
            for trial in 0..6 {
                if mode == "broad" {
                    for i in 0..300 {
                        let index = 1000 + trial * 300 + i;
                        fs::remove_file(&paths[index]).unwrap();
                        fs::write(nested.join(format!("broad-{trial}-{i}.md")), "new needle")
                            .unwrap();
                    }
                }
                if mode == "sparse" {
                    for i in 0..8 {
                        let index = trial * 16 + i;
                        fs::write(
                            &paths[index],
                            format!("# Changed {trial}-{i}\nneedle replacement"),
                        )
                        .unwrap();
                        fs::remove_file(&paths[trial * 16 + 8 + i]).unwrap();
                        fs::write(nested.join(format!("new-{trial}-{i}.md")), "new needle")
                            .unwrap();
                    }
                }
                let ((a, ta), (b, tb)) = if trial % 2 == 0 {
                    (run(&a, true), run(&b, aa))
                } else {
                    let right = run(&b, aa);
                    (run(&a, true), right)
                };
                assert_eq!(a.rows, b.rows);
                assert_eq!(a.versions, b.versions);
                assert_eq!(a.metrics.observed, count);
                assert_eq!(a.metrics.observed, b.metrics.observed);
                assert_eq!(a.metrics.reused, b.metrics.reused);
                assert_eq!(a.metrics.read_files, b.metrics.read_files);
                assert_eq!(
                    a.metrics.read_files,
                    match mode {
                        "warm" => 0,
                        "sparse" => 16,
                        _ => 300,
                    }
                );
                assert!(a.metrics.fts_used && b.metrics.fts_used);
                let ap = a.metrics.phases.as_ref().unwrap();
                let bp = b.metrics.phases.as_ref().unwrap();
                println!(
                    "BITMAP_PAIR {mode},{trial},{},{},{},{},{},{},{}",
                    ta.as_secs_f64() * 1000.,
                    tb.as_secs_f64() * 1000.,
                    ap.reconcile.as_secs_f64() * 1000.,
                    bp.reconcile.as_secs_f64() * 1000.,
                    a.metrics.observed,
                    a.metrics.read_files,
                    a.rows.len()
                );
            }
        }
    }

    #[test]
    fn observed_path_layout_preserves_deleted_and_replaced_notes() {
        let fixture = Fixture::new("observed-layout");
        let root = fixture.root();
        fs::write(root.join("one.md"), "targettoken one").unwrap();
        fs::write(root.join("two.md"), "targettoken two").unwrap();
        fs::write(root.join("other.md"), "other text").unwrap();
        let baseline = fixture.scan("targettoken");
        assert_eq!(baseline.rows.len(), 2);
        fs::remove_file(root.join("one.md")).unwrap();
        fs::write(root.join("two.md"), "changed body").unwrap();
        fs::write(root.join("new.md"), "targettoken new").unwrap();
        let changed = fixture.scan("targettoken");
        assert_eq!(changed.rows.len(), 1);
        assert_eq!(changed.rows[0].0, root.join("new.md"));
        let legacy = indexed_with_observed_layout(
            &root,
            None,
            &fixture.cache(),
            "targettoken",
            Arc::new(AtomicBool::new(false)),
            "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY);",
        )
        .unwrap();
        assert_eq!(legacy.rows, changed.rows);
        assert_eq!(legacy.versions, changed.versions);
        assert_eq!(legacy.metrics.observed, changed.metrics.observed);
        assert!(legacy.index_error.is_none());
    }

    #[test]
    fn integer_observed_rows_match_independent_path_catalog_after_changes() {
        use std::os::unix::ffi::OsStringExt;
        let fixture = Fixture::new("observed-id-layout");
        let root = fixture.root();
        let paths = [
            root.join("same.md"),
            root.join("remove.md"),
            root.join("rewrite.md"),
            root.join(std::ffi::OsString::from_vec(b"raw-\xff.md".to_vec())),
        ];
        for path in &paths {
            fs::write(path, "# Original\nneedle old").unwrap();
        }
        let a = fixture.cache().join("a");
        let b = fixture.cache().join("b");
        let compare = |query| {
            let run = |cache: &Path, layout| {
                indexed_with_observed_layout(
                    &root,
                    None,
                    cache,
                    query,
                    Arc::new(AtomicBool::new(false)),
                    layout,
                )
                .unwrap()
            };
            let left = run(
                &a,
                "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;",
            );
            let right = run(&b, OBSERVED_ID_DDL);
            assert_eq!(left.rows, right.rows);
            assert_eq!(left.versions, right.versions);
            assert_eq!(left.metrics.observed, right.metrics.observed);
            assert_eq!(left.metrics.reused, right.metrics.reused);
            assert_eq!(left.metrics.read_files, right.metrics.read_files);
            assert!(left.index_error.is_none() && right.index_error.is_none());
            let catalog = |cache: &Path| {
                let db = Connection::open(cache_path(&root, cache)).unwrap();
                let mut stmt = db.prepare("SELECT id,path,stamp,title,body,normalized,modified,nanos FROM documents ORDER BY id").unwrap();
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, Vec<u8>>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, String>(5)?,
                            r.get::<_, i64>(6)?,
                            r.get::<_, i64>(7)?,
                        ))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                db.execute(
                    "INSERT INTO document_search(document_search,rank) VALUES('integrity-check',1)",
                    [],
                )
                .unwrap();
                rows
            };
            assert_eq!(catalog(&a), catalog(&b));
            right
        };
        assert_eq!(compare("needle").rows.len(), 4);
        let db = Connection::open(cache_path(&root, &b)).unwrap();
        assert!(observed_id_layout_available(&db).unwrap());
        db.execute_batch("CREATE TRIGGER unknown_document_trigger AFTER UPDATE ON documents BEGIN SELECT 1; END;").unwrap();
        assert!(!observed_id_layout_available(&db).unwrap());
        assert_eq!(compare("needle").rows.len(), 4);
        db.execute_batch("DROP TRIGGER unknown_document_trigger")
            .unwrap();
        assert!(observed_id_layout_available(&db).unwrap());
        drop(db);

        fs::remove_file(&paths[1]).unwrap();
        fs::write(&paths[2], "# Rewritten\nchanged text").unwrap();
        fs::write(root.join("new.md"), "# New\nneedle new").unwrap();
        assert_eq!(compare("needle").rows.len(), 3);
        assert_eq!(compare("changed").rows.len(), 1);
        assert_eq!(compare("").rows.len(), 4);
        for cache in [&a, &b] {
            assert!(
                indexed_with_observed_layout(
                    &root,
                    None,
                    cache,
                    "needle",
                    Arc::new(AtomicBool::new(true)),
                    if cache == &a {
                        "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;"
                    } else {
                        OBSERVED_ID_DDL
                    }
                )
                .is_err()
            );
        }
        assert_eq!(compare("needle").rows.len(), 3);
    }

    #[test]
    #[ignore = "paired real Notes integer observed-row reconciliation"]
    fn benchmark_observed_id_layout() {
        let count = 20_000;
        let fixture = Fixture::new("observed-id-bench");
        let root = fixture.root();
        let mut nested = root.clone();
        for depth in 0..8 {
            nested.push(format!("long-directory-{depth:02}-0123456789abcdef"));
        }
        fs::create_dir_all(&nested).unwrap();
        let paths: Vec<_> = (0..count)
            .map(|i| nested.join(format!("{:05}-测试.md", i * 7919 % count)))
            .collect();
        for (i, path) in paths.iter().enumerate() {
            fs::write(
                path,
                format!(
                    "# Title {i}\n{} body",
                    if i % 250 == 0 { "needle" } else { "ordinary" }
                ),
            )
            .unwrap();
        }
        let a = fixture.cache().join("a");
        let b = fixture.cache().join("b");
        let legacy = "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;";
        let candidate = if std::env::var_os("JWM_NOTES_ID_AA").is_some() {
            legacy
        } else {
            OBSERVED_ID_DDL
        };
        let query = "needle";
        let run = |cache: &Path, ddl| {
            let _phases = PhaseGuard::enable();
            let start = Instant::now();
            let snapshot = indexed_with_observed_layout(
                &root,
                None,
                cache,
                query,
                Arc::new(AtomicBool::new(false)),
                ddl,
            )
            .unwrap();
            let elapsed = start.elapsed();
            assert!(snapshot.index_error.is_none());
            (snapshot, elapsed)
        };
        let (first, _) = run(&a, legacy);
        let (second, _) = run(&b, candidate);
        assert_eq!(first.rows, second.rows);
        assert_eq!(first.versions, second.versions);
        for mode in ["warm", "sparse"] {
            for trial in 0..6 {
                if mode == "sparse" {
                    for i in 0..8 {
                        let index = trial * 16 + i;
                        fs::write(
                            &paths[index],
                            format!("# Changed {trial}-{i}\nneedle replacement"),
                        )
                        .unwrap();
                        fs::remove_file(&paths[trial * 16 + 8 + i]).unwrap();
                        fs::write(nested.join(format!("new-{trial}-{i}.md")), "new needle")
                            .unwrap();
                    }
                }
                let ((a, ta), (b, tb)) = if trial % 2 == 0 {
                    (run(&a, legacy), run(&b, candidate))
                } else {
                    let right = run(&b, candidate);
                    (run(&a, legacy), right)
                };
                assert_eq!(a.rows, b.rows);
                assert_eq!(a.versions, b.versions);
                assert_eq!(a.metrics.observed, count);
                assert_eq!(a.metrics.observed, b.metrics.observed);
                assert_eq!(a.metrics.reused, b.metrics.reused);
                assert_eq!(a.metrics.read_files, b.metrics.read_files);
                if mode == "warm" {
                    assert_eq!(a.metrics.read_files, 0);
                } else {
                    assert_eq!(a.metrics.read_files, 16);
                }
                let ap = a.metrics.phases.as_ref().unwrap();
                let bp = b.metrics.phases.as_ref().unwrap();
                println!(
                    "OBSERVED_ID_PAIR {mode},{trial},{},{},{},{},{},{}",
                    ta.as_secs_f64() * 1000.,
                    tb.as_secs_f64() * 1000.,
                    ap.reconcile.as_secs_f64() * 1000.,
                    bp.reconcile.as_secs_f64() * 1000.,
                    a.metrics.observed,
                    a.rows.len()
                );
            }
        }
    }

    #[test]
    #[ignore = "paired real Notes reconciliation by observed-path table layout"]
    fn benchmark_observed_path_layout() {
        let fixture = Fixture::new("observed-layout-bench");
        let root = fixture.root();
        for i in 0..10_000 {
            let marker = if i % 250 == 0 { "needle" } else { "ordinary" };
            fs::write(
                root.join(format!("{:05} 中文.md", i * 7919 % 10_000)),
                format!("# Title {i}\n{marker} stable body"),
            )
            .unwrap();
        }
        let query = "needle";
        let initial = fixture.scan(query);
        assert!(initial.index_error.is_none());
        assert_eq!(initial.rows.len(), 40);
        let legacy = "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY);";
        let candidate = "CREATE TEMP TABLE observed(path BLOB PRIMARY KEY) WITHOUT ROWID;";
        for trial in 0..14 {
            let run = |ddl| {
                let start = Instant::now();
                let snapshot = indexed_with_observed_layout(
                    &root,
                    None,
                    &fixture.cache(),
                    query,
                    Arc::new(AtomicBool::new(false)),
                    ddl,
                )
                .unwrap();
                let elapsed = start.elapsed().as_secs_f64() * 1000.;
                assert_eq!(snapshot.rows, initial.rows);
                assert_eq!(snapshot.versions, initial.versions);
                assert_eq!(snapshot.metrics.observed, 10_000);
                assert_eq!(snapshot.metrics.reused, 10_000);
                assert_eq!(snapshot.metrics.read_files, 0);
                assert!(snapshot.index_error.is_none());
                elapsed
            };
            let (old, new) = if trial % 2 == 0 {
                (run(legacy), run(candidate))
            } else {
                let new = run(candidate);
                (run(legacy), new)
            };
            println!("OBSERVED_PATH_PAIR {trial},{old:.6},{new:.6}");
        }
    }

    #[test]
    #[ignore = "scoped performance measurement with 1000 owned notes and raw samples"]
    fn benchmark_persistent_fts_1000_notes() {
        let fixture = Fixture::new("benchmark");
        for index in 0..1000 {
            let token = if index % 50 == 0 {
                "targettoken"
            } else {
                "ordinary"
            };
            fs::write(
                fixture.root().join(format!("{index:04}.md")),
                format!(
                    "Notebook {index}\n{}\n{token}\n<!-- jwm-tags: work -->\n",
                    "stable local text ".repeat(60)
                ),
            )
            .unwrap();
        }
        let corpus_bytes: u64 = fs::read_dir(fixture.root())
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum();
        let load_before = fs::read_to_string("/proc/loadavg").unwrap_or_default();
        let initial = fixture.scan("targettoken");
        assert!(initial.index_error.is_none());
        for _ in 0..5 {
            fixture.scan("targettoken");
        }
        let mut samples = Vec::new();
        let mut times = Vec::new();
        for _ in 0..30 {
            let started = Instant::now();
            let result = scan(
                &fixture.root(),
                &fixture.cache(),
                "targettoken",
                Arc::new(AtomicBool::new(false)),
            );
            let elapsed = started.elapsed().as_secs_f64() * 1000.;
            match result {
                Ok(snapshot) if snapshot.index_error.is_none() && snapshot.metrics.fts_used && snapshot.metrics.read_files == 0 && snapshot.metrics.observed == 1000 && snapshot.metrics.reused == 1000 && snapshot.rows.len() == 20 => {
                    times.push(elapsed);
                    samples.push(serde_json::json!({"status":"passed", "elapsed_ms":elapsed, "metrics":snapshot.metrics_json()}));
                }
                Ok(snapshot) => samples.push(serde_json::json!({"status":"failed", "elapsed_ms":elapsed, "metrics":snapshot.metrics_json()})),
                Err(error) => samples.push(serde_json::json!({"status":"failed", "elapsed_ms":elapsed, "error":error})),
            }
        }
        times.sort_by(f64::total_cmp);
        let percentile = |value: f64| {
            if times.is_empty() {
                None
            } else {
                times
                    .get((times.len() as f64 * value).ceil() as usize - 1)
                    .copied()
            }
        };
        let model = fs::read_to_string("/proc/cpuinfo")
            .unwrap_or_default()
            .lines()
            .find(|line| line.starts_with("model name"))
            .unwrap_or("unavailable")
            .to_owned();
        let source_hash = format!(
            "{:x}",
            Sha256::digest(
                [
                    include_bytes!("notes_search.rs").as_slice(),
                    include_bytes!("notes.rs").as_slice(),
                    include_bytes!("../../jwm_knowledge/src/markdown.rs").as_slice(),
                    include_bytes!("../Cargo.lock").as_slice()
                ]
                .concat()
            )
        );
        eprintln!(
            "NOTES_FTS_BENCHMARK {}",
            serde_json::json!({"scope":"backend reconciliation plus literal FTS query; 1000 owned 1KiB notes; warm filesystem cache; fresh connection each query", "profile":if cfg!(debug_assertions) {"debug"} else {"release"}, "corpus_bytes":corpus_bytes, "sqlite":rusqlite::version(), "load_before":load_before, "load_after":fs::read_to_string("/proc/loadavg").unwrap_or_default(), "cgroup_cpu_max":fs::read_to_string("/sys/fs/cgroup/cpu.max").unwrap_or_default(), "cgroup_memory_max":fs::read_to_string("/sys/fs/cgroup/memory.max").unwrap_or_default(), "cpu":model, "architecture":std::env::consts::ARCH, "kernel":fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default(), "memory":fs::read_to_string("/proc/meminfo").unwrap_or_default(), "source_sha256":source_hash, "initial_index_ms":initial.metrics.elapsed_ms, "warmups":5, "samples":samples, "successful_samples":times.len(), "percentiles":"nearest rank, successful samples", "p50_ms":percentile(0.50), "p95_ms":percentile(0.95), "p99_ms":percentile(0.99)})
        );
        assert_eq!(times.len(), 30);
    }
}
