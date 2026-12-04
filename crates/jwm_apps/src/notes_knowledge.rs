//! Derived, notebook-local stable IDs and reverse references in a private cache.
use super::{MAX_TEXT_BYTES, read_limited, search};
use crate::notes_scope::{NotebookScope, descriptor_path};
use jwm_content_core::FileVersion;
use jwm_knowledge::markdown::{document_id, links, valid_id};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Statement, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, Metadata, OpenOptions},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    time::Duration,
};

const APPLICATION_ID: i64 = 0x4a574e4b;
const SCHEMA_VERSION: i64 = 1;
const MAX_ENTRIES: usize = 250_000;
const MAX_DEPTH: usize = 32;
const CANCELLED: &str = "知识索引已取消。";
const CHANGED: &str = "建立知识索引期间笔记或目录已更改，请重试。";
const SCHEMA: &str = "
CREATE TABLE scope(root_identity BLOB NOT NULL CHECK(length(root_identity)=16)) STRICT;
CREATE TABLE documents(
    path BLOB PRIMARY KEY,
    version BLOB NOT NULL CHECK(length(version)=56),
    title TEXT NOT NULL,
    note_id TEXT
) STRICT, WITHOUT ROWID;
CREATE INDEX document_ids ON documents(note_id) WHERE note_id IS NOT NULL;
CREATE TABLE refs(
    path BLOB NOT NULL REFERENCES documents(path) ON DELETE CASCADE,
    target TEXT NOT NULL,
    PRIMARY KEY (path, target)
) STRICT, WITHOUT ROWID;
CREATE INDEX ref_targets ON refs(target, path);";

struct Target {
    path: PathBuf,
    version: Vec<u8>,
}

/// The exact lookup requested by the current Notes operation. The connection and
/// all unrelated metadata stay on the worker.
pub(super) struct Index {
    root: PathBuf,
    pub root_identity: (u64, u64),
    target: Option<Target>,
    pub rows: super::NotesRows,
    pub versions: HashMap<PathBuf, FileVersion>,
    #[cfg(test)]
    reused: usize,
}

impl Index {
    pub fn refresh(
        root: &Path,
        scope: Option<&NotebookScope>,
        cache: &Path,
        id: &str,
        backlinks: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<Self, String> {
        if !valid_id(id) || scope.is_some_and(|scope| scope.root() != root) {
            return Err("知识索引目标无效。".into());
        }
        if cancelled() {
            return Err(CANCELLED.into());
        }
        let opened = scope.map_or_else(|| open_directory(root), NotebookScope::directory)?;
        let root_identity = version(&opened)?.identity();
        let mut connection = cache_connection(root, cache)?;
        let tx = sqlite(connection.transaction_with_behavior(TransactionBehavior::Immediate))?;
        initialize(&tx, root_identity)?;
        sqlite(tx.execute(
            "CREATE TEMP TABLE seen(path BLOB PRIMARY KEY) WITHOUT ROWID",
            [],
        ))?;
        #[cfg(test)]
        let reused;
        {
            let mut stage = Stage::new(&tx)?;
            walk(
                root,
                &opened,
                &cancelled,
                &mut |path, anchored, observed| {
                    let relative = path.strip_prefix(root).map_err(|_| CHANGED)?;
                    stage.observe(relative, anchored, &observed)
                },
            )?;
            #[cfg(test)]
            {
                reused = stage.reused;
            }
        }
        sqlite(tx.execute(
            "DELETE FROM documents WHERE path NOT IN (SELECT path FROM seen)",
            [],
        ))?;
        confirm_versions(&tx, root, &opened, &cancelled)?;
        let duplicate: Option<String> = sqlite(
            tx.query_row(
                "SELECT note_id FROM documents WHERE note_id IS NOT NULL
             GROUP BY note_id HAVING count(*) > 1 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional(),
        )?;
        if let Some(id) = duplicate {
            return Err(format!(
                "文档 ID {id} 重复，请为复制的笔记删除 ID 元数据后重新生成链接。"
            ));
        }
        let target = sqlite(
            tx.query_row(
                "SELECT path, version FROM documents WHERE note_id=?1",
                [id],
                |row| {
                    Ok(Target {
                        path: root.join(decode_path(row.get(0)?)),
                        version: row.get(1)?,
                    })
                },
            )
            .optional(),
        )?;
        let mut index = Self {
            root: root.to_owned(),
            root_identity,
            target,
            rows: Vec::new(),
            versions: HashMap::new(),
            #[cfg(test)]
            reused,
        };
        if backlinks && index.target.is_some() {
            index.read_backlinks(&tx, scope, id, &cancelled)?;
        }
        verify_root(root, scope, root_identity)?;
        if cancelled() {
            return Err(CANCELLED.into());
        }
        sqlite(tx.commit())?;
        Ok(index)
    }

    fn read_backlinks(
        &mut self,
        connection: &Connection,
        scope: Option<&NotebookScope>,
        id: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(), String> {
        let mut query = sqlite(connection.prepare(
            "SELECT d.path, d.version, d.title FROM refs r
             JOIN documents d ON d.path=r.path WHERE r.target=?1 ORDER BY r.path",
        ))?;
        let mut results = sqlite(query.query([id]))?;
        while let Some(row) = sqlite(results.next())? {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            let path = self.root.join(decode_path(sqlite(row.get(0))?));
            let expected: Vec<u8> = sqlite(row.get(1))?;
            let observed = version(&self.member(scope, &path)?)?;
            if observed.cache_key_bytes().as_slice() != expected {
                return Err(CHANGED.into());
            }
            let title = sqlite(row.get(2))?;
            self.versions.insert(path.clone(), observed);
            self.rows.push((path, title));
        }
        Ok(())
    }

    fn member(&self, scope: Option<&NotebookScope>, path: &Path) -> Result<File, String> {
        let relative = path.strip_prefix(&self.root).map_err(|_| CHANGED)?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(CHANGED.into());
        }
        match scope {
            Some(scope) => search::open_scoped_member(scope, path),
            None => search::open_member(&self.root, self.root_identity, path),
        }
    }

    fn open_target(&self, scope: Option<&NotebookScope>) -> Result<(&Target, File), String> {
        let target = self.target.as_ref().ok_or("链接目标不在当前笔记目录中。")?;
        let file = self.member(scope, &target.path)?;
        if version(&file)?.cache_key_bytes().as_slice() != target.version {
            return Err(CHANGED.into());
        }
        Ok((target, file))
    }

    pub fn resolve(&self, scope: Option<&NotebookScope>) -> Result<PathBuf, String> {
        self.open_target(scope)
            .map(|(target, _)| target.path.clone())
    }

    pub fn open(
        &self,
        id: &str,
        scope: Option<&NotebookScope>,
    ) -> Result<(super::TextFile, String), String> {
        let (target, pinned) = self.open_target(scope)?;
        let (mut document, text) =
            super::TextFile::load(gio::File::for_path(descriptor_path(&pinned)))?;
        if document.stamp.cache_key_bytes().as_slice() != target.version
            || document_id(&text)?.as_deref() != Some(id)
        {
            return Err(CHANGED.into());
        }
        self.open_target(scope)?;
        document.file = gio::File::for_path(&target.path);
        Ok((document, text))
    }
}

fn decode_path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes))
}

fn confirm_versions(
    connection: &Connection,
    root: &Path,
    opened: &File,
    cancelled: &impl Fn() -> bool,
) -> Result<(), String> {
    // A file can be edited in place after its first directory was visited.
    // Confirm the complete set of versions before publishing a lookup.
    let mut lookup = sqlite(connection.prepare("SELECT version FROM documents WHERE path=?1"))?;
    let mut confirmed = 0_i64;
    walk(root, opened, cancelled, &mut |path, _, metadata| {
        let relative = path.strip_prefix(root).map_err(|_| CHANGED)?;
        let saved: Option<Vec<u8>> = sqlite(
            lookup
                .query_row([relative.as_os_str().as_bytes()], |row| row.get(0))
                .optional(),
        )?;
        if saved.as_deref() != Some(&FileVersion::from(&metadata).cache_key_bytes()) {
            return Err(CHANGED.into());
        }
        confirmed += 1;
        Ok(())
    })?;
    let expected =
        sqlite(connection.query_row("SELECT count(*) FROM seen", [], |row| row.get::<_, i64>(0)))?;
    if confirmed != expected {
        return Err(CHANGED.into());
    }
    Ok(())
}

fn sqlite<T>(result: rusqlite::Result<T>) -> Result<T, String> {
    result.map_err(|error| format!("无法使用笔记知识索引：{error}"))
}

fn cache_path(root: &Path, cache: &Path) -> PathBuf {
    cache.join(format!(
        "links-{:x}.sqlite3",
        Sha256::digest(root.as_os_str().as_bytes())
    ))
}

fn cache_connection(root: &Path, cache: &Path) -> Result<Connection, String> {
    let io = |error: std::io::Error| error.to_string();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(cache)
        .map_err(io)?;
    let metadata = fs::symlink_metadata(cache).map_err(io)?;
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("知识索引缓存目录必须由当前用户私有持有。".into());
    }
    let path = cache_path(root, cache);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(io)?;
    let metadata = file.metadata().map_err(io)?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err("知识索引缓存不是私有普通文件。".into());
    }
    let connection = sqlite(Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ))?;
    sqlite(connection.busy_timeout(Duration::from_secs(2)))?;
    sqlite(connection.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA temp_store=FILE;
         PRAGMA cache_size=-8192; PRAGMA max_page_count=262144;",
    ))?;
    Ok(connection)
}

fn initialize(connection: &Connection, identity: (u64, u64)) -> Result<(), String> {
    let application: i64 =
        sqlite(connection.pragma_query_value(None, "application_id", |row| row.get(0)))?;
    let schema: i64 =
        sqlite(connection.pragma_query_value(None, "user_version", |row| row.get(0)))?;
    match (application, schema) {
        (0, 0) => {
            let empty = sqlite(connection.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get::<_, bool>(0),
            ))?;
            if !empty {
                return Err("已有文件不是 Notes 知识索引，已保留。".into());
            }
            sqlite(connection.execute_batch(SCHEMA))?;
            sqlite(connection.pragma_update(None, "application_id", APPLICATION_ID))?;
            sqlite(connection.pragma_update(None, "user_version", SCHEMA_VERSION))?;
        }
        (APPLICATION_ID, SCHEMA_VERSION) => (),
        _ => return Err("知识索引缓存格式不受支持，已保留。".into()),
    }
    let mut key = [0; 16];
    key[..8].copy_from_slice(&identity.0.to_le_bytes());
    key[8..].copy_from_slice(&identity.1.to_le_bytes());
    let saved: Option<Vec<u8>> = sqlite(
        connection
            .query_row("SELECT root_identity FROM scope", [], |row| row.get(0))
            .optional(),
    )?;
    if saved.as_deref() != Some(&key) {
        sqlite(connection.execute_batch("DELETE FROM documents; DELETE FROM scope;"))?;
        sqlite(connection.execute("INSERT INTO scope VALUES(?1)", [&key]))?;
    }
    Ok(())
}

struct Stage<'a> {
    current: Statement<'a>,
    seen: Statement<'a>,
    upsert: Statement<'a>,
    clear_refs: Statement<'a>,
    add_ref: Statement<'a>,
    #[cfg(test)]
    reused: usize,
}

impl<'a> Stage<'a> {
    fn new(connection: &'a Connection) -> Result<Self, String> {
        Ok(Self {
            current: sqlite(connection.prepare("SELECT version FROM documents WHERE path=?1"))?,
            seen: sqlite(connection.prepare("INSERT INTO seen VALUES(?1)"))?,
            upsert: sqlite(connection.prepare(
                "INSERT INTO documents(path,version,title,note_id) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(path) DO UPDATE SET version=excluded.version, title=excluded.title,
                 note_id=excluded.note_id",
            ))?,
            clear_refs: sqlite(connection.prepare("DELETE FROM refs WHERE path=?1"))?,
            add_ref: sqlite(connection.prepare("INSERT OR IGNORE INTO refs VALUES(?1,?2)"))?,
            #[cfg(test)]
            reused: 0,
        })
    }

    fn observe(
        &mut self,
        relative: &Path,
        anchored: &Path,
        observed: &Metadata,
    ) -> Result<(), String> {
        let path = relative.as_os_str().as_bytes();
        let stamp = FileVersion::from(observed);
        let key = stamp.cache_key_bytes();
        let current: Option<Vec<u8>> =
            sqlite(self.current.query_row([path], |row| row.get(0)).optional())?;
        if current.as_deref() == Some(&key) {
            #[cfg(test)]
            {
                self.reused += 1;
            }
        } else {
            let pinned = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
                .open(anchored)
                .map_err(|error| error.to_string())?;
            let held = pinned.metadata().map_err(|error| error.to_string())?;
            if !held.is_file() || FileVersion::from(&held) != stamp {
                return Err(CHANGED.into());
            }
            let file = File::open(descriptor_path(&pinned)).map_err(|error| error.to_string())?;
            let content = read_limited(&file)?;
            if version(&file)? != stamp {
                return Err(CHANGED.into());
            }
            let text = std::str::from_utf8(&content).map_err(|_| "知识索引遇到非 UTF-8 笔记。")?;
            sqlite(self.upsert.execute(params![
                path,
                key,
                crate::note_title(text),
                document_id(text)?
            ]))?;
            sqlite(self.clear_refs.execute([path]))?;
            for (_, id) in links(text) {
                sqlite(self.add_ref.execute(params![path, id]))?;
            }
        }
        let named = fs::symlink_metadata(anchored).map_err(|error| error.to_string())?;
        if !named.is_file() || FileVersion::from(&named) != stamp {
            return Err(CHANGED.into());
        }
        sqlite(self.seen.execute([path]))?;
        Ok(())
    }
}

fn walk(
    root: &Path,
    opened: &File,
    cancelled: &impl Fn() -> bool,
    visit: &mut impl FnMut(&Path, &Path, Metadata) -> Result<(), String>,
) -> Result<(), String> {
    fn descend(
        directory: &Path,
        opened: &File,
        depth: usize,
        observed: &mut usize,
        cancelled: &impl Fn() -> bool,
        visit: &mut impl FnMut(&Path, &Path, Metadata) -> Result<(), String>,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "知识索引目录超过 {MAX_DEPTH} 层，无法确认完整结果。"
            ));
        }
        let before = version(opened)?;
        let anchor = descriptor_path(opened);
        for entry in fs::read_dir(anchor).map_err(|error| error.to_string())? {
            if cancelled() {
                return Err(CANCELLED.into());
            }
            *observed += 1;
            if *observed > MAX_ENTRIES {
                return Err(format!(
                    "知识索引目录超过 {MAX_ENTRIES} 项，无法确认完整结果。"
                ));
            }
            let entry = entry.map_err(|error| error.to_string())?;
            let name = entry.file_name();
            let path = directory.join(&name);
            let anchored = descriptor_path(opened).join(&name);
            let metadata = fs::symlink_metadata(&anchored).map_err(|error| error.to_string())?;
            if metadata.is_dir() && !name.as_bytes().starts_with(b".") {
                let child = open_directory(&anchored)?;
                if FileVersion::from(&metadata) != version(&child)? {
                    return Err(CHANGED.into());
                }
                descend(&path, &child, depth + 1, observed, cancelled, visit)?;
            } else if metadata.is_file()
                && path.extension().is_some_and(|extension| {
                    ["md", "markdown", "txt"]
                        .iter()
                        .any(|kind| extension.eq_ignore_ascii_case(kind))
                })
            {
                if metadata.len() > MAX_TEXT_BYTES {
                    return Err("知识索引遇到超过 8 MiB 的笔记，无法确认完整结果。".into());
                }
                visit(&path, &anchored, metadata)?;
            }
        }
        if version(opened)? != before {
            return Err(CHANGED.into());
        }
        Ok(())
    }
    descend(root, opened, 0, &mut 0, cancelled, visit)
}

fn open_directory(path: &Path) -> Result<File, String> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| error.to_string())
}

fn version(file: &File) -> Result<FileVersion, String> {
    file.metadata()
        .map(|metadata| FileVersion::from(&metadata))
        .map_err(|error| error.to_string())
}

fn verify_root(
    root: &Path,
    scope: Option<&NotebookScope>,
    expected: (u64, u64),
) -> Result<(), String> {
    if let Some(scope) = scope {
        scope.verify()?;
    } else if version(&open_directory(root)?)?.identity() != expected {
        return Err(CHANGED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jwm_knowledge::markdown::{new_id, with_identity};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-notes-links-{}", new_id().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn reuses_exact_versions_and_rebuilds_legacy_metadata_without_writing_the_notebook() {
        let fixture = Fixture::new();
        let root = fixture.0.join("notes");
        let cache = fixture.0.join("cache");
        fs::create_dir(&root).unwrap();
        let target = root.join("target.md");
        let source = root.join("source.txt");
        let old_json = root.join(".jwm-knowledge-index.json");
        let legacy = b"{\"schema_version\":3,\"entries\":[],\"reused_entries\":17}";
        fs::write(&old_json, legacy).unwrap();
        fs::write(&target, with_identity("Target", ID)).unwrap();
        fs::write(
            &source,
            format!("Source\n\n[[id:{ID}|Target]] [[id:{ID}|Again]]"),
        )
        .unwrap();
        let scope = NotebookScope::open(&root).unwrap();
        let refresh = || Index::refresh(&root, Some(&scope), &cache, ID, true, || false);
        let before = version(&scope.directory().unwrap()).unwrap();
        let first = refresh().unwrap();
        assert_eq!(first.reused, 0);
        assert_eq!(first.rows, vec![(source.clone(), "Source".into())]);
        let second = refresh().unwrap();
        assert_eq!(second.reused, 2);
        assert_eq!(fs::read(&old_json).unwrap(), legacy);
        assert_eq!(version(&scope.directory().unwrap()).unwrap(), before);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);

        let moved = root.join("renamed.markdown");
        fs::rename(&target, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &target).unwrap();
        assert!(second.resolve(Some(&scope)).is_err());
        let moved_index = refresh().unwrap();
        assert_eq!(moved_index.reused, 1);
        assert_eq!(moved_index.resolve(Some(&scope)).unwrap(), moved);
        fs::remove_file(&source).unwrap();
        assert!(refresh().unwrap().rows.is_empty());

        let duplicate = root.join("duplicate.md");
        fs::copy(&moved, &duplicate).unwrap();
        assert!(refresh().err().unwrap().contains("重复"));
        fs::remove_file(&duplicate).unwrap();
        assert_eq!(refresh().unwrap().reused, 1);
        assert!(Index::refresh(&root, Some(&scope), &cache, ID, true, || true).is_err());

        let replaced = fixture.0.join("replaced-notebook");
        fs::rename(&root, &replaced).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(refresh().is_err());
        assert!(moved_index.resolve(Some(&scope)).is_err());
    }

    #[test]
    fn finds_a_wiki_reference_at_the_end_of_an_eight_mib_note() {
        let fixture = Fixture::new();
        let root = fixture.0.join("notes");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("target.md"), with_identity("Target", ID)).unwrap();
        let tail = format!("\n\n[[id:{ID}|Target]]\n");
        let mut bytes = vec![b'x'; MAX_TEXT_BYTES as usize - tail.len()];
        bytes.extend_from_slice(tail.as_bytes());
        let source = root.join("source.md");
        fs::write(&source, bytes).unwrap();
        let index =
            Index::refresh(&root, None, &fixture.0.join("cache"), ID, true, || false).unwrap();
        assert_eq!(index.rows.len(), 1);
        assert_eq!(index.rows[0].0, source);
    }
}
