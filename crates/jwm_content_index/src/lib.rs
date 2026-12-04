#![cfg(target_os = "linux")]
//! Journaled local content catalogs, scoped to roots the user has enabled.

mod extract;
pub use extract::{PHOTO_WORKER_ARGUMENT, photo_worker};

use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexEntry, PreviewSource, WalkOptions, check_index_root,
    open_indexed_preview, visit_local_index,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Statement, TransactionBehavior, params,
    params_from_iter, types::Value,
};
use std::{
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io,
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
const MAX_RESEARCH_DOCS: usize = 20_000;
const MAX_RESEARCH_BYTES: usize = 512 * 1024 * 1024;
pub const SEARCH_RESULT_LIMIT: usize = 120;
pub const SEARCH_QUERY_MAX_BYTES: usize = 256;
pub const TEXT_BODY_INDEX_BYTES: usize = 64 * 1024;
const INDEX_LIMIT: WalkOptions = WalkOptions {
    entries: 8192,
    directories: 512,
    depth: 12,
    show_hidden: false,
};
const RESEARCH_LIMIT: WalkOptions = WalkOptions {
    entries: 65_536,
    directories: 4_096,
    depth: 24,
    show_hidden: false,
};
static ACTIVE_SCANS: AtomicUsize = AtomicUsize::new(0);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Fold literal research terms and complete, boundary-quoted phrases.
pub fn research_terms(query: &str) -> Vec<String> {
    let mut remaining = query.trim_start();
    let mut terms = Vec::new();
    while !remaining.is_empty() {
        if let Some((phrase, tail)) = remaining
            .strip_prefix('"')
            .and_then(|value| value.split_once('"'))
            && !phrase.trim().is_empty()
            && (tail.is_empty() || tail.starts_with(char::is_whitespace))
        {
            terms.push(phrase.to_lowercase());
            remaining = tail.trim_start();
        } else {
            let end = remaining
                .find(char::is_whitespace)
                .unwrap_or(remaining.len());
            terms.push(remaining[..end].to_lowercase());
            remaining = remaining[end..].trim_start();
        }
    }
    terms
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub enum Kind {
    Image = 1,
    Music,
    Note,
    Video,
    Pdf,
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
                "pdf" => Self::Pdf,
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
            5 => Ok(Self::Pdf),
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

impl Scope {
    pub fn root(&self) -> &Root {
        &self.root
    }

    pub fn is_indexed(&self) -> bool {
        self.generation > 0
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    scope: Scope,
    document_id: i64,
    relative: PathBuf,
    parent: FileIdentity,
    item: FileIdentity,
    version: [u8; 56],
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pdf_coverage: Option<PdfCoverage>,
}

impl Hit {
    pub fn path(&self) -> PathBuf {
        self.scope.root.path.join(&self.relative)
    }

    pub fn root(&self) -> &Root {
        &self.scope.root
    }

    pub fn relative_path(&self) -> &Path {
        &self.relative
    }

    pub fn pdf_coverage(&self) -> Option<PdfCoverage> {
        self.pdf_coverage
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PdfCoverage {
    Unavailable,
    Extracted {
        page_count: u32,
        examined_pages: u32,
        text_pages: u32,
        truncated: bool,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub struct IndexedPdfPage {
    pub page: u32,
    pub text: String,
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
    pub pdf_unavailable: usize,
    pub pdf_partial: usize,
    pub pdf_no_text: usize,
    pub pdf_text_pages: usize,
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

fn search_fields(relative: &Path, fields: extract::Fields) -> (String, String, String, bool) {
    let filename = jwm_file_core::display_native_name(relative.file_name().unwrap_or_default());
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
}

struct ResearchPayload {
    title: String,
    detail: String,
    folded: String,
    enriched: bool,
    coverage: Option<PdfCoverage>,
    pages: Vec<extract::pdf::PdfPage>,
}

impl ResearchPayload {
    fn extract(
        kind: Kind,
        relative: &Path,
        source: PreviewSource,
        cancel: &Cancellation,
    ) -> Option<Self> {
        let (fields, coverage, pages) = if kind == Kind::Pdf {
            match extract::pdf_extract(source, cancel) {
                Ok(pdf) => {
                    let mut body = String::new();
                    for page in &pdf.pages {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(&page.text);
                    }
                    let coverage = PdfCoverage::Extracted {
                        page_count: pdf.page_count,
                        examined_pages: pdf.examined_pages,
                        text_pages: pdf.pages.len() as u32,
                        truncated: pdf.truncated,
                    };
                    let fields = extract::Fields {
                        body,
                        enriched: true,
                        ..Default::default()
                    };
                    (fields, Some(coverage), pdf.pages)
                }
                Err(_) => (
                    extract::Fields::default(),
                    Some(PdfCoverage::Unavailable),
                    Vec::new(),
                ),
            }
        } else {
            let fields = extract::extract(kind, source, cancel);
            if !fields.enriched {
                return None;
            }
            (fields, None, Vec::new())
        };
        let (title, detail, folded, enriched) = search_fields(relative, fields);
        Some(Self {
            title,
            detail,
            folded,
            enriched,
            coverage,
            pages,
        })
    }
}

struct ResearchStage<'conn> {
    previous: Statement<'conn>,
    write: Statement<'conn>,
    write_page: Statement<'conn>,
    eligible: usize,
    bytes: usize,
    summary: Scan,
}

impl<'conn> ResearchStage<'conn> {
    fn new(db: &'conn Connection) -> Result<Self> {
        Ok(Self {
            previous: db.prepare(
                "SELECT length(CAST(d.title AS BLOB)) + length(CAST(d.detail AS BLOB))
                        + length(CAST(d.folded AS BLOB)) + length(d.relative) + COALESCE(p.text_bytes, 0),
                        p.page_count,p.examined_pages,p.text_pages,p.truncated
                 FROM docs d LEFT JOIN research_pdf p ON p.document_id=d.id
                 WHERE d.root_id=? AND d.relative=? AND d.version=? AND d.kind=? AND d.enriched=1
                 AND (d.kind!=5 OR p.page_count IS NOT NULL)",
            )?,
            write: db.prepare(
                "INSERT INTO research_stage(relative,parent,item,version,kind,title,detail,folded,enriched,
                   page_count,examined_pages,text_pages,pdf_truncated,pdf_bytes)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )?,
            write_page: db.prepare("INSERT INTO research_stage_pages(relative,page,plain) VALUES (?,?,?)")?,
            eligible: 0,
            bytes: 0,
            summary: Scan::default(),
        })
    }

    fn observe(
        &mut self,
        snapshot: &Scope,
        entry: IndexEntry<'_>,
        cancel: &Cancellation,
    ) -> Result<()> {
        cancel.check()?;
        let Some(kind @ (Kind::Note | Kind::Pdf)) = Kind::of_path(entry.relative) else {
            return Ok(());
        };
        if entry.kind != FileKind::Regular {
            return Ok(());
        }
        self.eligible += 1;
        if self.eligible > MAX_RESEARCH_DOCS {
            return Err("Research root exceeds the document budget".into());
        }
        let open = || {
            open_indexed_preview(
                &snapshot.root.path,
                snapshot.root.identity,
                entry.relative,
                entry.parent_identity,
                entry.identity,
                cancel,
            )
        };
        let Ok(source) = open() else {
            cancel.check()?;
            self.summary.skipped += 1;
            return Ok(());
        };
        let version = source.version().cache_key_bytes();
        let relative = entry.relative.as_os_str().as_bytes();
        let previous = self
            .previous
            .query_row(
                params![snapshot.id, relative, version.as_slice(), kind as i64],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)? as usize,
                        if kind == Kind::Pdf {
                            Some(pdf_coverage(row, 1)?)
                        } else {
                            None
                        },
                    ))
                },
            )
            .optional()?;
        let payload = if previous.is_none() {
            let Some(payload) = ResearchPayload::extract(kind, entry.relative, source, cancel)
            else {
                cancel.check()?;
                self.summary.skipped += 1;
                return Ok(());
            };
            Some(payload)
        } else {
            None
        };
        cancel.check()?;
        if !open().is_ok_and(|fresh| fresh.version().cache_key_bytes() == version) {
            cancel.check()?;
            self.summary.skipped += 1;
            return Ok(());
        }
        let mut pdf_bytes = 0;
        let coverage = if let Some((bytes, coverage)) = previous {
            self.bytes += bytes;
            self.summary.reused += 1;
            coverage
        } else if let Some(payload) = &payload {
            pdf_bytes = payload
                .pages
                .iter()
                .map(|page| page.text.len())
                .sum::<usize>();
            self.bytes += payload.title.len()
                + payload.detail.len()
                + payload.folded.len()
                + relative.len()
                + pdf_bytes;
            payload.coverage
        } else {
            unreachable!("a verified research entry has a prior or staged payload");
        };
        if self.bytes > MAX_RESEARCH_BYTES {
            return Err("Research root exceeds the indexed payload budget".into());
        }
        let (page_count, examined_pages, text_pages, truncated) = match coverage {
            Some(PdfCoverage::Extracted {
                page_count,
                examined_pages,
                text_pages,
                truncated,
            }) => {
                self.summary.pdf_text_pages += text_pages as usize;
                if truncated || examined_pages < page_count {
                    self.summary.pdf_partial += 1;
                } else if text_pages == 0 {
                    self.summary.pdf_no_text += 1;
                }
                (Some(page_count), examined_pages, text_pages, truncated)
            }
            Some(PdfCoverage::Unavailable) => {
                self.summary.pdf_unavailable += 1;
                (None, 0, 0, false)
            }
            None => (None, 0, 0, false),
        };
        self.write.execute(params![
            relative,
            stamp(entry.parent_identity).as_slice(),
            stamp(entry.identity).as_slice(),
            version.as_slice(),
            kind as i64,
            payload.as_ref().map(|payload| payload.title.as_str()),
            payload.as_ref().map(|payload| payload.detail.as_str()),
            payload.as_ref().map(|payload| payload.folded.as_str()),
            payload.as_ref().map(|payload| payload.enriched),
            page_count,
            examined_pages,
            text_pages,
            truncated,
            pdf_bytes as i64,
        ])?;
        if let Some(payload) = payload {
            for page in payload.pages {
                cancel.check()?;
                self.write_page
                    .execute(params![relative, page.page, page.text])?;
            }
        }
        self.summary.indexed += 1;
        Ok(())
    }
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
        Self::open(directory, true)
    }

    /// Open a catalog only when it already exists.
    pub fn open_existing(directory: &Path) -> Result<Option<Self>> {
        match Self::open(directory, false) {
            Ok(store) => Ok(Some(store)),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn open(directory: &Path, create: bool) -> Result<Self> {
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
            .create(create)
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
        let conn = if create {
            Connection::open(path)?
        } else {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?
        };
        conn.busy_timeout(Duration::from_millis(750))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self(conn))
    }

    /// Read the exact authorization and published generation for a stored root.
    pub fn scope_at(&self, path: &Path) -> Result<Option<Scope>> {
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

    /// A rebuild has published a snapshot for this authorization, even if it is empty.
    pub fn indexed(&self, root: &Root) -> Result<bool> {
        Ok(self
            .scope_at(&root.path)?
            .is_some_and(|scope| scope.root == *root && scope.is_indexed()))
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
        self.rebuild_scope(root, cancel, None, || Ok(()))
    }

    /// Publish only Markdown and plain-text documents in this catalog, if
    /// the caller's authorization check succeeds just before commit.
    /// Use a separate catalog if other file types also need to be indexed.
    pub fn rebuild_text(
        &mut self,
        root: &Root,
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<Scan> {
        self.rebuild_scope(root, cancel, Some(Kind::Note), before_publish)
    }

    /// Build a larger text and PDF research catalog with disk-backed staging.
    /// Unchanged versions retain their existing fields. The published generation
    /// remains queryable until enumeration, extraction and authorization finish.
    pub fn rebuild_research(
        &mut self,
        root: &Root,
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<Scan> {
        let _permit = Permit::acquire()?;
        cancel.check()?;
        let snapshot = self
            .scope_at(&root.path)?
            .filter(|scope| scope.root == *root)
            .ok_or("Enable the current content root before indexing")?;
        self.0.pragma_update(None, "temp_store", "FILE")?;
        self.0.execute_batch(include_str!("research-stage.sql"))?;
        let result = self.stage_research(&snapshot, cancel).and_then(|summary| {
            self.publish_research(&snapshot, cancel, before_publish)?;
            Ok(summary)
        });
        // Staging is private to this connection and disposable after either outcome.
        let _ = self.0.execute_batch(
            "DROP TABLE temp.research_stage_pages;
             DROP TABLE temp.research_stage;
             DROP TABLE temp.research_stage_root;",
        );
        result
    }

    fn stage_research(&mut self, snapshot: &Scope, cancel: &Cancellation) -> Result<Scan> {
        let transaction = self.0.transaction()?;
        let summary = {
            let mut stage = ResearchStage::new(&transaction)?;
            let stop = Cancellation::default();
            let mut failure = None;
            let outcome = visit_local_index(
                &snapshot.root.path,
                snapshot.root.identity,
                RESEARCH_LIMIT,
                &stop,
                |entry| {
                    if let Err(error) = stage.observe(snapshot, entry, cancel) {
                        failure = Some(error);
                        stop.cancel();
                    }
                },
            );
            if let Some(error) = failure {
                return Err(error);
            }
            cancel.check()?;
            if outcome?.incomplete {
                return Err(
                    "Research root exceeds the traversal budget or has unreadable directories"
                        .into(),
                );
            }
            stage.summary
        };
        transaction.commit()?;
        Ok(summary)
    }

    fn publish_research(
        &mut self,
        snapshot: &Scope,
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        check_index_root(&snapshot.root.path, snapshot.root.identity)?;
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
        tx.execute(
            "INSERT INTO research_stage_root(id) VALUES (?)",
            [snapshot.id],
        )?;
        tx.execute_batch(include_str!("research-publish.sql"))?;
        check_index_root(&snapshot.root.path, snapshot.root.identity)?;
        cancel.check()?;
        before_publish()?;
        cancel.check()?;
        tx.commit()?;
        Ok(())
    }

    fn rebuild_scope(
        &mut self,
        root: &Root,
        cancel: &Cancellation,
        filter: Option<Kind>,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<Scan> {
        let _permit = Permit::acquire()?;
        let snapshot = self
            .scope_at(&root.path)?
            .filter(|scope| scope.root == *root)
            .ok_or("Enable the current content root before indexing")?;
        let mut observations = Vec::new();
        let outcome = visit_local_index(&root.path, root.identity, INDEX_LIMIT, cancel, |entry| {
            if entry.kind == FileKind::Regular
                && let Some(kind) = Kind::of_path(entry.relative)
                && kind != Kind::Pdf
                && filter.is_none_or(|filter| kind == filter)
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
                search_fields(&relative, extract::extract(kind, source, cancel))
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
        before_publish()?;
        cancel.check()?;
        tx.commit()?;
        summary.indexed = documents.len();
        Ok(summary)
    }

    pub fn search(&self, query: &str, kind: Option<Kind>) -> Result<Search> {
        let (hits, has_more) =
            self.search_hits(query, kind, None, None, SEARCH_RESULT_LIMIT, false)?;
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

    /// Search only the supplied, currently enabled roots. Reject a changed
    /// root or authorization, and apply the scope before the result limit.
    /// Use `confirm` before reading a hit. Run on a worker.
    pub fn search_roots(&self, roots: &[Root], query: &str, kind: Option<Kind>) -> Result<Search> {
        if roots.len() > MAX_ROOTS as usize {
            return Err("At most eight content roots can be searched".into());
        }
        let mut scopes = Vec::<Scope>::new();
        for root in roots {
            if scopes.iter().any(|scope| scope.root == *root) {
                continue;
            }
            let scope = self
                .scope_at(&root.path)?
                .filter(|scope| scope.root == *root)
                .ok_or("Content root is not enabled for this identity")?;
            validate_root(root)?;
            scopes.push(scope);
        }
        let (hits, has_more) =
            self.search_hits(query, kind, Some(&scopes), None, SEARCH_RESULT_LIMIT, false)?;
        for scope in &scopes {
            validate_root(&scope.root)?;
            if self.scope_at(&scope.root.path)?.as_ref() != Some(scope) {
                return Err("Content index authorization or generation changed".into());
            }
        }
        Ok(Search {
            hits,
            has_more,
            roots: scopes.into_iter().map(|scope| scope.root).collect(),
        })
    }

    /// Read a bounded page in one exact catalog generation using a raw relative
    /// path as the exclusive continuation key. `None` means the scope expired.
    pub fn search_scope_page(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_scope(scope, query, kind, after_relative, limit, false)
    }

    /// Search a research snapshot, yielding one hit per Markdown, text or PDF document.
    /// Quoted phrases are literal, and the raw path key is exclusive.
    pub fn search_research_scope_page(
        &self,
        scope: &Scope,
        query: &str,
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_scope(scope, query, None, after_relative, limit, true)
    }

    fn search_scope(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        after_relative: Option<&Path>,
        limit: usize,
        research: bool,
    ) -> Result<Option<Search>> {
        if !(1..=SEARCH_RESULT_LIMIT).contains(&limit) {
            return Err("Invalid content search page size".into());
        }
        let current = || -> Result<bool> {
            Ok(scope.is_indexed()
                && validate_root(&scope.root).is_ok()
                && self.scope_at(&scope.root.path)?.as_ref() == Some(scope))
        };
        if !current()? {
            return Ok(None);
        }
        let after = after_relative.map(|relative| (scope.root.path.as_path(), relative));
        let (hits, has_more) = self.search_hits(
            query,
            kind,
            Some(std::slice::from_ref(scope)),
            after,
            limit,
            research,
        )?;
        if !current()? {
            return Ok(None);
        }
        Ok(Some(Search {
            hits,
            has_more,
            roots: vec![scope.root.clone()],
        }))
    }

    fn search_hits(
        &self,
        query: &str,
        kind: Option<Kind>,
        scopes: Option<&[Scope]>,
        after: Option<(&Path, &Path)>,
        limit: usize,
        research: bool,
    ) -> Result<(Vec<Hit>, bool)> {
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err("Content query is longer than 256 bytes".into());
        }
        if scopes.is_some_and(|scopes| scopes.is_empty()) {
            return Ok((Vec::new(), false));
        }
        let terms = if research {
            research_terms(query)
        } else {
            query
                .to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        };
        let mut long = Vec::new();
        let mut short = Vec::new();
        for word in terms {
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
             d.parent,d.item,d.version,d.kind,d.title,d.detail,d.id,
             p.page_count,p.examined_pages,p.text_pages,p.truncated
             FROM {from} JOIN roots r ON r.id=d.root_id
             LEFT JOIN research_pdf p ON p.document_id=d.id WHERE 1"
        );
        if !long.is_empty() {
            sql.push_str(" AND content_terms MATCH ?");
            args.push(Value::Text(long.join(" AND ")));
        }
        for term in short {
            sql.push_str(" AND instr(d.folded,?) > 0");
            args.push(Value::Text(term));
        }
        if let Some(kind) = kind {
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        } else if research {
            sql.push_str(" AND d.kind IN (?,?)");
            args.push(Value::Integer(Kind::Note as i64));
            args.push(Value::Integer(Kind::Pdf as i64));
        }
        if let Some(scopes) = scopes {
            sql.push_str(" AND (r.id,r.incarnation,r.generation) IN (VALUES ");
            for (position, scope) in scopes.iter().enumerate() {
                if position > 0 {
                    sql.push(',');
                }
                sql.push_str("(?,?,?)");
                args.push(Value::Integer(scope.id));
                args.push(Value::Blob(scope.incarnation.to_vec()));
                args.push(Value::Integer(scope.generation));
            }
            sql.push(')');
        }
        if let Some((root, relative)) = after {
            sql.push_str(" AND (r.path,d.relative) > (?,?)");
            args.push(Value::Blob(root.as_os_str().as_bytes().to_vec()));
            args.push(Value::Blob(relative.as_os_str().as_bytes().to_vec()));
        }
        sql.push_str(" ORDER BY r.path,d.relative LIMIT ?");
        args.push(Value::Integer((limit + 1) as i64));
        let mut stmt = self.0.prepare(&sql)?;
        let mut hits = stmt
            .query_map(params_from_iter(args), |row| {
                let kind = Kind::from_sql(row.get(9)?)?;
                Ok(Hit {
                    scope: scope(row)?,
                    document_id: row.get(12)?,
                    relative: path(row, 5)?,
                    parent: identity(bytes(row, 6)?),
                    item: identity(bytes(row, 7)?),
                    version: bytes(row, 8)?,
                    kind,
                    title: row.get(10)?,
                    detail: row.get(11)?,
                    pdf_coverage: if kind == Kind::Pdf {
                        Some(pdf_coverage(row, 13)?)
                    } else {
                        None
                    },
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = hits.len() > limit;
        hits.truncate(limit);
        Ok((hits, has_more))
    }

    /// Read bounded, cached PDF page text for the selected hit's catalog generation.
    /// Use `confirm` and then current PDF extraction before displaying or capturing evidence.
    pub fn indexed_pdf_pages(&self, hit: &Hit) -> Result<Vec<IndexedPdfPage>> {
        if hit.kind != Kind::Pdf {
            return Ok(Vec::new());
        }
        let root = &hit.scope.root;
        let verify = || -> Result<()> {
            validate_root(root)?;
            if self.scope_at(&root.path)?.as_ref() != Some(&hit.scope) {
                return Err("Content index result has expired".into());
            }
            Ok(())
        };
        verify()?;
        let pages = self
            .0
            .prepare(
                "SELECT p.page,p.plain FROM research_pdf_pages p JOIN docs d ON d.id=p.document_id
             WHERE d.id=? AND d.root_id=? AND d.relative=? AND d.version=? ORDER BY p.page",
            )?
            .query_map(
                params![
                    hit.document_id,
                    hit.scope.id,
                    hit.relative.as_os_str().as_bytes(),
                    hit.version.as_slice()
                ],
                |row| {
                    Ok(IndexedPdfPage {
                        page: row.get(0)?,
                        text: row.get(1)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        verify()?;
        Ok(pages)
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

fn pdf_coverage(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<PdfCoverage> {
    let Some(page_count) = row.get(start)? else {
        return Ok(PdfCoverage::Unavailable);
    };
    Ok(PdfCoverage::Extracted {
        page_count,
        examined_pages: row.get(start + 1)?,
        text_pages: row.get(start + 2)?,
        truncated: row.get(start + 3)?,
    })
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

    fn owned(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "jwm-content-index-test-{}-{name}",
            std::process::id()
        ));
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
        let work = owned("incremental");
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

    #[test]
    fn scoped_text_retrieval_keeps_the_selected_root_visible_past_global_limit() {
        let work = owned("scoped");
        let archive = work.join("a-archive");
        let live = work.join("b-live");
        fs::create_dir(&archive).unwrap();
        fs::create_dir(&live).unwrap();
        for item in 0..1_000 {
            fs::write(
                archive.join(format!("document-{item:04}.txt")),
                format!("Archived jterm_core playlist-pos 短词 archive-reference-{item:04}\n"),
            )
            .unwrap();
        }
        let active_note = live.join("selected.md");
        fs::write(&active_note, "# Selected\njterm_core playlist-pos 短词\n").unwrap();
        fs::write(
            live.join("other.md"),
            "# Other\njtermXcore playlistXpos 短词\n",
        )
        .unwrap();
        let archive = root(archive);
        let live = root(live);
        let selected = std::slice::from_ref(&live);
        let mut index = Store::at(&work.join("state")).unwrap();
        let cancel = Cancellation::default();
        let query = "JTERM_CORE PLAYLIST-POS 短词";
        assert!(index.search_roots(selected, query, None).is_err());
        assert!(
            index
                .search_roots(&[], query, None)
                .unwrap()
                .hits
                .is_empty()
        );
        index.enable(&archive).unwrap();
        index.enable(&live).unwrap();
        assert!(!index.indexed(&live).unwrap());
        assert!(
            index
                .rebuild_text(&live, &cancel, || Err("Knowledge root revoked".into()))
                .is_err()
        );
        assert!(!index.indexed(&live).unwrap());
        assert!(
            index
                .search_roots(selected, query, None)
                .unwrap()
                .hits
                .is_empty()
        );
        let scan = index.rebuild(&archive, &cancel).unwrap();
        assert_eq!((scan.indexed, scan.skipped), (1_000, 0));
        assert_eq!(index.rebuild(&live, &cancel).unwrap().indexed, 2);

        let global = index.search(query, Some(Kind::Note)).unwrap();
        assert_eq!(global.hits.len(), SEARCH_RESULT_LIMIT);
        assert!(global.has_more);
        assert!(global.hits.iter().all(|hit| hit.root() == &archive));

        let scoped = index
            .search_roots(selected, query, Some(Kind::Note))
            .unwrap();
        assert_eq!(scoped.roots, selected);
        assert!(!scoped.has_more);
        assert_eq!(scoped.hits.len(), 1);
        let selected_hit = &scoped.hits[0];
        assert_eq!(selected_hit.root(), &live);
        assert_eq!(selected_hit.relative_path(), Path::new("selected.md"));
        assert_eq!(selected_hit.path(), active_note);
        assert!(index.confirm(selected_hit, &cancel).is_ok());
        assert_eq!(
            index
                .search_roots(selected, "短词", None)
                .unwrap()
                .hits
                .len(),
            2
        );
        assert!(
            index
                .search_roots(selected, query, Some(Kind::Image))
                .unwrap()
                .hits
                .is_empty()
        );

        let both = [archive.clone(), live.clone()];
        let tail = index
            .search_roots(&both, "archive-reference-0999", None)
            .unwrap();
        assert_eq!(tail.roots, both);
        assert_eq!(tail.hits.len(), 1);
        assert_eq!(tail.hits[0].relative_path(), Path::new("document-0999.txt"));
        assert!(index.confirm(&tail.hits[0], &cancel).is_ok());
        assert!(
            index
                .search_roots(selected, "archive-reference-0999", None)
                .unwrap()
                .hits
                .is_empty()
        );

        fs::write(&active_note, "Revised text with different bytes\n").unwrap();
        assert!(index.confirm(selected_hit, &cancel).is_err());
        fs::rename(&live.path, work.join("previous-live")).unwrap();
        fs::create_dir(&live.path).unwrap();
        assert!(index.search_roots(selected, query, None).is_err());
        assert!(index.search_roots(&both, query, None).is_err());
        index.revoke(&archive).unwrap();
        assert!(
            index
                .search_roots(std::slice::from_ref(&archive), query, None)
                .is_err()
        );
        drop(index);
        fs::remove_dir_all(work).unwrap();
    }
}
