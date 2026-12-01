#![cfg(target_os = "linux")]
//! Journaled local content catalogs, scoped to roots the user has enabled.

mod extract;
pub use extract::{PHOTO_WORKER_ARGUMENT, photo_worker};

use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, PreviewSource, WalkOptions, check_index_root,
    open_indexed_preview, visit_local_index,
};
use rusqlite::{
    Connection, OptionalExtension, TransactionBehavior, params, params_from_iter, types::Value,
};
use std::{
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const SCHEMA: &str = include_str!("schema.sql");
const MAX_ROOTS: i64 = 8;
const MAX_DOCS: usize = 2048;
const MAX_ROOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESULTS: usize = 120;
const MAX_QUERY: usize = 256;
const INDEX_LIMIT: WalkOptions = WalkOptions {
    entries: 8192,
    directories: 512,
    depth: 12,
    show_hidden: false,
};
static ACTIVE_SCANS: AtomicUsize = AtomicUsize::new(0);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum Kind {
    Image = 1,
    Music,
    Note,
    Video,
}

impl Kind {
    pub fn of_path(path: &Path) -> Option<Self> {
        Some(
            match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
                "png" | "jpeg" | "jpg" | "webp" | "tiff" | "tif" | "gif" | "bmp" | "pnm"
                | "ppm" | "pgm" | "pbm" | "pam" | "ico" => Self::Image,
                "mp3" | "flac" | "ogg" | "opus" | "m4a" | "wav" | "aac" => Self::Music,
                "md" | "markdown" | "txt" => Self::Note,
                "mp4" | "mkv" | "mov" | "webm" | "avi" | "mpeg" | "mpg" | "m4v" | "ts" => {
                    Self::Video
                }
                _ => return None,
            },
        )
    }

    fn from_sql(raw: i64) -> rusqlite::Result<Self> {
        match raw {
            1 => Ok(Self::Image),
            2 => Ok(Self::Music),
            3 => Ok(Self::Note),
            4 => Ok(Self::Video),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

fn stamp(identity: FileIdentity) -> [u8; 16] {
    let mut raw = [0; 16];
    raw[..8].copy_from_slice(&identity.device.to_le_bytes());
    raw[8..].copy_from_slice(&identity.inode.to_le_bytes());
    raw
}

fn identity(raw: [u8; 16]) -> FileIdentity {
    FileIdentity {
        device: u64::from_le_bytes(raw[..8].try_into().unwrap()),
        inode: u64::from_le_bytes(raw[8..].try_into().unwrap()),
    }
}

fn bytes<const N: usize>(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<[u8; N]> {
    row.get::<_, Vec<u8>>(column)?
        .try_into()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

fn path(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<PathBuf> {
    row.get::<_, Vec<u8>>(column)
        .map(|raw| PathBuf::from(OsString::from_vec(raw)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub path: PathBuf,
    pub identity: FileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    id: i64,
    incarnation: [u8; 16],
    generation: i64,
    root: Root,
}

#[derive(Clone, Debug)]
pub struct Hit {
    scope: Scope,
    relative: PathBuf,
    parent: FileIdentity,
    item: FileIdentity,
    version: [u8; 56],
    pub kind: Kind,
    pub title: String,
    pub detail: String,
}

impl Hit {
    pub fn path(&self) -> PathBuf {
        self.scope.root.path.join(&self.relative)
    }
}

#[derive(Default, Debug)]
pub struct Search {
    pub hits: Vec<Hit>,
    pub has_more: bool,
    pub roots: Vec<Root>,
}

#[derive(Debug, Default)]
pub struct Scan {
    pub indexed: usize,
    pub reused: usize,
    pub skipped: usize,
}

struct Permit;

impl Permit {
    fn acquire() -> Result<Self> {
        ACTIVE_SCANS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < 2).then_some(active + 1)
            })
            .map(|_| Self)
            .map_err(|_| "Content indexing workers are busy".into())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE_SCANS.fetch_sub(1, Ordering::Release);
    }
}

struct Doc {
    relative: PathBuf,
    parent: FileIdentity,
    item: FileIdentity,
    version: [u8; 56],
    kind: Kind,
    title: String,
    detail: String,
    folded: String,
    enriched: bool,
}

pub struct Store(Connection);

impl Store {
    pub fn from_environment() -> Result<Self> {
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".local/state"))
            })
            .ok_or("No absolute local state directory")?;
        Self::at(&state.join("jwm/content-index"))
    }

    pub fn at(directory: &Path) -> Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err("Content index state directory is not private".into());
        }
        let path = directory.join("content.sqlite");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err("Content index database is not private".into());
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_millis(750))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self(conn))
    }

    fn scope_at(&self, path: &Path) -> Result<Option<Scope>> {
        Ok(self
            .0
            .query_row(
                "SELECT id,incarnation,generation,path,identity FROM roots WHERE path=?",
                [path.as_os_str().as_bytes()],
                scope,
            )
            .optional()?)
    }

    pub fn enabled(&self, root: &Root) -> Result<bool> {
        Ok(self
            .scope_at(&root.path)?
            .is_some_and(|scope| scope.root == *root))
    }

    /// The caller obtains the root from an explicit user consent action.
    pub fn enable(&mut self, root: &Root) -> Result<()> {
        validate_root(root)?;
        let observed = self.scope_at(&root.path)?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx
            .query_row(
                "SELECT id,incarnation,generation,path,identity FROM roots WHERE path=?",
                [root.path.as_os_str().as_bytes()],
                scope,
            )
            .optional()?;
        if observed != current {
            return Err("Content index authorization changed".into());
        }
        if let Some(current) = current {
            if current.root == *root {
                return Ok(());
            }
            tx.execute("DELETE FROM roots WHERE id=?", [current.id])?;
        }
        if tx.query_row("SELECT count(*) FROM roots", [], |row| row.get::<_, i64>(0))? >= MAX_ROOTS
        {
            return Err("At most eight content roots can be enabled".into());
        }
        tx.execute(
            "INSERT INTO roots(path,identity) VALUES (?,?)",
            params![
                root.path.as_os_str().as_bytes(),
                stamp(root.identity).as_slice()
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Forget this authorization and the derived search content, not source files.
    pub fn revoke(&self, root: &Root) -> Result<()> {
        let removed = self.0.execute(
            "DELETE FROM roots WHERE path=? AND identity=?",
            params![
                root.path.as_os_str().as_bytes(),
                stamp(root.identity).as_slice()
            ],
        )?;
        if removed == 0 {
            return Err("Content index authorization changed".into());
        }
        Ok(())
    }

    /// Read the opted-in scope off the UI thread. The previous committed snapshot
    /// stays queryable while extraction is in flight. Publish in one short
    /// transaction, guarded against a concurrent refresh, revoke or replacement.
    pub fn rebuild(&mut self, root: &Root, cancel: &Cancellation) -> Result<Scan> {
        let _permit = Permit::acquire()?;
        let snapshot = self
            .scope_at(&root.path)?
            .filter(|scope| scope.root == *root)
            .ok_or("Enable the current content root before indexing")?;
        let mut observations = Vec::new();
        let outcome = visit_local_index(&root.path, root.identity, INDEX_LIMIT, cancel, |entry| {
            if entry.kind == FileKind::Regular
                && let Some(kind) = Kind::of_path(entry.relative)
            {
                observations.push((
                    entry.relative.to_path_buf(),
                    entry.parent_identity,
                    entry.identity,
                    kind,
                ));
            }
        })?;
        if outcome.incomplete || observations.len() > MAX_DOCS {
            return Err(
                "Content scope exceeds the indexing limits or has unreadable directories".into(),
            );
        }
        let mut documents = Vec::with_capacity(observations.len());
        let mut size = 0;
        let mut summary = Scan::default();
        for (relative, parent, item, kind) in observations {
            cancel.check()?;
            let Ok(source) =
                open_indexed_preview(&root.path, root.identity, &relative, parent, item, cancel)
            else {
                summary.skipped += 1;
                continue;
            };
            let version = source.version().cache_key_bytes();
            let reuse = self.0.query_row(
                "SELECT title,detail,folded FROM docs WHERE root_id=? AND relative=? AND version=? AND enriched=1",
                params![snapshot.id, relative.as_os_str().as_bytes(), version.as_slice()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
            ).optional()?;
            let (title, detail, folded, enriched) = if let Some((title, detail, folded)) = reuse {
                summary.reused += 1;
                (title, detail, folded, true)
            } else {
                let fields = extract::extract(kind, source, cancel);
                let filename =
                    jwm_file_core::display_native_name(relative.file_name().unwrap_or_default());
                let title = if fields.title.is_empty() {
                    filename.clone()
                } else {
                    fields.title
                };
                let folded = format!(
                    "{filename}\n{}\n{title}\n{}\n{}",
                    relative.to_string_lossy(),
                    fields.detail,
                    fields.body
                )
                .to_lowercase();
                (title, fields.detail, folded, fields.enriched)
            };
            cancel.check()?;
            if !open_indexed_preview(&root.path, root.identity, &relative, parent, item, cancel)
                .is_ok_and(|fresh| fresh.version().cache_key_bytes() == version)
            {
                summary.skipped += 1;
                continue;
            }
            size += title.len() + detail.len() + folded.len() + relative.as_os_str().len();
            if size > MAX_ROOT_BYTES {
                return Err("Content scope exceeds the metadata budget".into());
            }
            documents.push(Doc {
                relative,
                parent,
                item,
                version,
                kind,
                title,
                detail,
                folded,
                enriched,
            });
        }
        check_index_root(&root.path, root.identity)?;
        cancel.check()?;
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "UPDATE roots SET generation=generation+1 WHERE id=? AND incarnation=? AND generation=?",
            params![snapshot.id, snapshot.incarnation.as_slice(), snapshot.generation],
        )? != 1 {
            return Err("Content index authorization or generation changed".into());
        }
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS seen (path BLOB PRIMARY KEY) WITHOUT ROWID;
             DELETE FROM seen;",
        )?;
        {
            let mut seen = tx.prepare("INSERT INTO seen(path) VALUES (?)")?;
            let mut save = tx.prepare(
                "INSERT INTO docs(root_id,relative,parent,item,version,kind,title,detail,folded,enriched)
                 VALUES (?,?,?,?,?,?,?,?,?,?) ON CONFLICT(root_id,relative) DO UPDATE SET
                 parent=excluded.parent,item=excluded.item,version=excluded.version,
                 kind=excluded.kind,title=excluded.title,detail=excluded.detail,folded=excluded.folded,enriched=excluded.enriched
                 WHERE docs.version!=excluded.version OR docs.parent!=excluded.parent OR docs.enriched<excluded.enriched",
            )?;
            for doc in &documents {
                cancel.check()?;
                let key = doc.relative.as_os_str().as_bytes();
                seen.execute([key])?;
                save.execute(params![
                    snapshot.id,
                    key,
                    stamp(doc.parent).as_slice(),
                    stamp(doc.item).as_slice(),
                    doc.version.as_slice(),
                    doc.kind as i64,
                    doc.title,
                    doc.detail,
                    doc.folded,
                    doc.enriched
                ])?;
            }
        }
        tx.execute(
            "DELETE FROM docs WHERE root_id=? AND relative NOT IN(SELECT path FROM seen)",
            [snapshot.id],
        )?;
        check_index_root(&root.path, root.identity)?;
        cancel.check()?;
        tx.commit()?;
        summary.indexed = documents.len();
        Ok(summary)
    }

    pub fn search(&self, query: &str, kind: Option<Kind>) -> Result<Search> {
        if query.len() > MAX_QUERY {
            return Err("Content query is longer than 256 bytes".into());
        }
        let folded = query.to_lowercase();
        let mut long = Vec::new();
        let mut short = Vec::new();
        for word in folded.split_whitespace() {
            if word.chars().count() >= 3 {
                long.push(format!("\"{}\"", word.replace('"', "\"\"")));
            } else {
                short.push(word);
            }
        }
        let mut args = Vec::<Value>::new();
        let from = if long.is_empty() {
            "docs d"
        } else {
            "content_terms CROSS JOIN docs d ON d.id=content_terms.rowid"
        };
        let mut sql = format!(
            "SELECT r.id,r.incarnation,r.generation,r.path,r.identity,d.relative,
             d.parent,d.item,d.version,d.kind,d.title,d.detail FROM {from} JOIN roots r ON r.id=d.root_id WHERE 1"
        );
        if !long.is_empty() {
            sql.push_str(" AND content_terms MATCH ?");
            args.push(Value::Text(long.join(" AND ")));
        }
        for term in short {
            sql.push_str(" AND instr(d.folded,?) > 0");
            args.push(Value::Text(term.to_owned()));
        }
        if let Some(kind) = kind {
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        }
        sql.push_str(" ORDER BY r.path,d.relative LIMIT ?");
        args.push(Value::Integer((MAX_RESULTS + 1) as i64));
        let mut stmt = self.0.prepare(&sql)?;
        let mut hits = stmt
            .query_map(params_from_iter(args), |row| {
                Ok(Hit {
                    scope: scope(row)?,
                    relative: path(row, 5)?,
                    parent: identity(bytes(row, 6)?),
                    item: identity(bytes(row, 7)?),
                    version: bytes(row, 8)?,
                    kind: Kind::from_sql(row.get(9)?)?,
                    title: row.get(10)?,
                    detail: row.get(11)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = hits.len() > MAX_RESULTS;
        hits.truncate(MAX_RESULTS);
        let roots = self
            .0
            .prepare("SELECT path,identity FROM roots ORDER BY path")?
            .query_map([], |row| {
                Ok(Root {
                    path: path(row, 0)?,
                    identity: identity(bytes(row, 1)?),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Search {
            hits,
            has_more,
            roots,
        })
    }

    /// Obtain an ordinary, version-checked source for a current search result.
    pub fn confirm(&self, hit: &Hit, cancel: &Cancellation) -> Result<PreviewSource> {
        let root = &hit.scope.root;
        if self.scope_at(&root.path)?.as_ref() != Some(&hit.scope)
            || Kind::of_path(&hit.relative) != Some(hit.kind)
        {
            return Err("Content index result has expired".into());
        }
        let current = open_indexed_preview(
            &root.path,
            root.identity,
            &hit.relative,
            hit.parent,
            hit.item,
            cancel,
        )?;
        if current.version().cache_key_bytes() != hit.version {
            return Err("Indexed content has changed".into());
        }
        Ok(current)
    }
}

fn scope(row: &rusqlite::Row<'_>) -> rusqlite::Result<Scope> {
    Ok(Scope {
        id: row.get(0)?,
        incarnation: bytes(row, 1)?,
        generation: row.get(2)?,
        root: Root {
            path: path(row, 3)?,
            identity: identity(bytes(row, 4)?),
        },
    })
}

fn validate_root(root: &Root) -> Result<()> {
    if !root.path.is_absolute()
        || root.path.as_os_str().len() > 4096
        || root
            .path
            .components()
            .any(|part| part == Component::ParentDir)
    {
        return Err("Invalid content root".into());
    }
    check_index_root(&root.path, root.identity)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, DirBuilder};

    fn owned() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("jwm-content-index-test-{}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        path
    }

    fn root(path: PathBuf) -> Root {
        let metadata = path.metadata().unwrap();
        Root {
            path,
            identity: FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        }
    }

    #[test]
    fn explicit_roots_incremental_text_fts_revocation_and_identity_checks() {
        let work = owned();
        let first = work.join("one");
        let second = work.join("two");
        fs::create_dir_all(first.join("nested")).unwrap();
        fs::create_dir(&second).unwrap();
        let first_note = first.join("nested/source.md");
        let second_note = second.join("tracked.txt");
        fs::write(&first_note, "# Quartz log\nNébula and 星云 literal body.").unwrap();
        fs::write(&second_note, "# Other quartz\nResearch scope visible.").unwrap();
        fs::write(work.join("outside.md"), "secret symlink marker").unwrap();
        std::os::unix::fs::symlink(work.join("outside.md"), first.join("escape.md")).unwrap();
        let first = root(first);
        let second = root(second);
        let db = work.join("state");
        let cancel = Cancellation::default();

        let mut index = Store::at(&db).unwrap();
        assert_eq!(index.search("quartz", None).unwrap().hits.len(), 0);
        assert!(index.rebuild(&first, &cancel).is_err());
        index.enable(&first).unwrap();
        index.enable(&second).unwrap();
        assert_eq!(index.rebuild(&first, &cancel).unwrap().indexed, 1);
        assert_eq!(index.rebuild(&second, &cancel).unwrap().indexed, 1);
        assert_eq!(index.rebuild(&first, &cancel).unwrap().reused, 1);
        assert_eq!(
            index.search("QUARTZ", Some(Kind::Note)).unwrap().hits.len(),
            2
        );
        assert_eq!(
            index
                .search("quartz", Some(Kind::Music))
                .unwrap()
                .hits
                .len(),
            0
        );
        assert_eq!(index.search("nébula 星云", None).unwrap().hits.len(), 1);
        assert_eq!(index.search("secret", None).unwrap().hits.len(), 0);
        assert_eq!(index.search("\"\"\" unknown", None).unwrap().hits.len(), 0);
        let old = index.search("literal", None).unwrap().hits.remove(0);
        assert_eq!(old.path(), first_note);
        index.confirm(&old, &cancel).unwrap();

        fs::write(
            first_note.with_extension("replacement"),
            "newbody after substitution",
        )
        .unwrap();
        fs::rename(first_note.with_extension("replacement"), &first_note).unwrap();
        assert!(index.confirm(&old, &cancel).is_err());
        let blocked = Cancellation::default();
        blocked.cancel();
        assert!(index.rebuild(&first, &blocked).is_err());
        assert_eq!(index.search("literal", None).unwrap().hits.len(), 1);
        index.rebuild(&first, &cancel).unwrap();
        assert_eq!(index.search("literal", None).unwrap().hits.len(), 0);
        assert_eq!(index.search("newbody", None).unwrap().hits.len(), 1);

        let reopened = Store::at(&db).unwrap();
        let retained = reopened.search("quartz", None).unwrap();
        assert_eq!(retained.roots.len(), 2);
        assert_eq!(retained.hits.len(), 1);
        reopened.revoke(&second).unwrap();
        assert!(index.confirm(&retained.hits[0], &cancel).is_err());
        assert!(index.search("quartz", None).unwrap().hits.is_empty());
        assert!(second_note.is_file());
        drop(reopened);
        drop(index);
        fs::remove_dir_all(work).unwrap();
    }
}
