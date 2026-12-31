#![cfg(target_os = "linux")]
//! Journaled local content catalogs, scoped to roots the user has enabled.

mod extract;
mod question_english;
mod question_scoring;
mod question_tokens;
mod research_relevance;
mod research_work;
pub use extract::{PHOTO_WORKER_ARGUMENT, photo_worker};
pub use jwm_markdown::references::Kind as ReferenceKind;
pub use question_english::{
    EnglishQuestionMatch, english_question_evidence, english_question_evidence_batch,
    english_question_matches,
};
pub use question_scoring::{QuestionRanking, QuestionStatistics};
pub use question_tokens::cjk_question_terms;
pub use research_relevance::{
    MatchField, MatchFields, QuestionAfter, QuestionPage, QuestionRequest, QuestionTokenizer,
    RankedResearchHit, RankedResearchPage, RankedResearchRequest, ResearchRank, ScoredResearchHit,
    literal_search_tag,
};
pub use research_work::ResearchWork;

use jwm_content_core::text_formats::{supports_code, supports_log};
use jwm_file_core::{
    Cancellation, FileIdentity, FileKind, IndexEntry, PreviewSource, WalkOptions, check_index_root,
    open_indexed_preview, visit_local_index,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Statement, TransactionBehavior, params,
    params_from_iter, types::Value,
};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs::{self, DirBuilder, OpenOptions},
    io,
    ops::Range,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const SCHEMA: &str = include_str!("schema.sql");
// Advance when the catalog or queued-work schema changes.
const SCHEMA_REVISION: i64 = 3;
const MAX_ROOTS: i64 = 8;
const MAX_DOCS: usize = 2048;
const MAX_ROOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESEARCH_DOCS: usize = 120_000;
const MAX_RESEARCH_BYTES: usize = 768 * 1024 * 1024;
const MAX_RESEARCH_STAGE_BYTES: i64 = 1024 * 1024 * 1024;
const MAX_RESEARCH_CATALOG_BYTES: i64 = 4 * 1024 * 1024 * 1024;
const RESEARCH_NEARBY_DOCS: i64 = 512;
const HIT_COLUMNS: &str = "r.id,r.incarnation,r.generation,r.path,r.identity,d.relative,
    d.parent,d.item,d.version,d.kind,d.title,d.detail,d.id,
    p.page_count,p.examined_pages,p.text_pages,p.truncated";
pub const SEARCH_RESULT_LIMIT: usize = 120;
pub const SEARCH_QUERY_MAX_BYTES: usize = 256;
/// Maximum UTF-8 body prefix indexed for each research text document.
pub const TEXT_BODY_INDEX_BYTES: usize = 2 * 1024 * 1024;
/// Authored tags are read from a complete UTF-8 note up to the Notes limit.
pub const RESEARCH_TAG_SOURCE_BYTES: usize = 8 * 1024 * 1024;
pub const REFERENCE_SEARCH_LIMIT: usize = 256;
pub const REFERENCE_TARGET_LIMIT: usize = 1024;
// This version covers the authored references and tags published in one set.
const REFERENCE_EXTRACTOR_REVISION: i64 = 2;
// Includes the lexical body coverage used alongside name relevance.
const RELEVANCE_EXTRACTOR_REVISION: i64 = 3;
const INDEX_LIMIT: WalkOptions = WalkOptions {
    entries: 8192,
    directories: 512,
    depth: 12,
    show_hidden: false,
};
/// Traversal budget for a complete watched or explicit research rebuild.
pub const RESEARCH_WALK_OPTIONS: WalkOptions = WalkOptions {
    entries: 160_000,
    directories: 16_384,
    depth: 24,
    show_hidden: false,
};
static ACTIVE_SCANS: AtomicUsize = AtomicUsize::new(0);

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Whole-source limits that retrying the same scan cannot resolve.
#[derive(Debug)]
pub enum ResearchLimit {
    Traversal,
    Documents,
    Payload,
}

impl std::fmt::Display for ResearchLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Traversal => "Research root exceeds the traversal budget",
            Self::Documents => "Research root exceeds the document budget",
            Self::Payload => "Research root exceeds the indexed payload budget",
        })
    }
}

impl std::error::Error for ResearchLimit {}

fn limit_database(db: &Connection, schema: &str, bytes: i64) -> Result<i64> {
    let page_size: i64 = db.pragma_query_value(Some(schema), "page_size", |row| row.get(0))?;
    let original: i64 = db.pragma_query_value(Some(schema), "max_page_count", |row| row.get(0))?;
    let limit = original.min(bytes / page_size);
    let used: i64 = db.pragma_query_value(Some(schema), "page_count", |row| row.get(0))?;
    if used > limit {
        return Err("Research index database exceeds the size budget".into());
    }
    db.pragma_update(Some(schema), "max_page_count", limit)?;
    Ok(original)
}

fn english_question_available(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='question_en')",
        [],
        |row| row.get(0),
    )?)
}

fn sqlite_full(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    error.downcast_ref::<rusqlite::Error>().is_some_and(|error| {
        matches!(error,rusqlite::Error::SqliteFailure(code,_) if code.code == rusqlite::ErrorCode::DiskFull)
    })
}

// Existing revision-3 catalogs retain their original trigger. Upgrade only
// that exact known definition, as part of a normal writer transaction.
// No read-side migration, FTS rebuild, or extra generation change is needed.
const LEGACY_CONTENT_TERMS_UPDATE: &str = "CREATE TRIGGER docs_update AFTER UPDATE ON docs BEGIN
    INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
    INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
END";

fn upgrade_content_terms_update(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let trigger: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type='trigger' AND name='docs_update'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if trigger.as_deref() == Some(LEGACY_CONTENT_TERMS_UPDATE) {
        tx.execute_batch(
            "DROP TRIGGER docs_update;
             CREATE TRIGGER docs_update AFTER UPDATE ON docs
             WHEN new.id <> old.id OR new.folded <> old.folded BEGIN
                 INSERT INTO content_terms(content_terms, rowid, folded) VALUES ('delete', old.id, old.folded);
                 INSERT INTO content_terms(rowid, folded) VALUES (new.id, new.folded);
             END;",
        )?;
    }
    Ok(())
}

fn upgrade_schema(db: &mut Connection, budget: i64) -> Result<()> {
    limit_database(db, "main", budget)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA)?;
    tx.execute_batch(include_str!("research-work.sql"))?;
    tx.execute_batch("INSERT INTO question_en(question_en) VALUES('rebuild');")?;
    tx.pragma_update(None, "user_version", SCHEMA_REVISION)?;
    tx.commit()?;
    Ok(())
}

fn initialize_schema(db: &mut Connection, budget: i64) -> Result<()> {
    let version = db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
    if version >= SCHEMA_REVISION {
        return Ok(());
    }
    let legacy = version == 2
        && !english_question_available(db)?
        && db.query_row(
            "SELECT count(*)=8 FROM sqlite_schema WHERE type='table' AND name IN
         ('roots','docs','content_terms','question_cjk','research_work','research_ready',
          'research_catalog_size','research_relevance_roots')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
    match upgrade_schema(db, budget) {
        Err(error) if legacy && sqlite_full(error.as_ref()) => {
            // The failed transaction has rolled back the optional Porter DDL.
            // Mark this capability decision in an existing header page so reads
            // do not repeatedly attempt a large migration on a full catalog.
            if let Err(marker) = db.pragma_update(None, "user_version", SCHEMA_REVISION)
                && !sqlite_full(&marker)
            {
                return Err(marker.into());
            }
            Ok(())
        }
        result => result,
    }
}

fn retry_english_question_index(
    db: &mut Connection,
    budget: i64,
    cancel: &Cancellation,
) -> Result<bool> {
    cancel.check()?;
    if english_question_available(db)? {
        return Ok(true);
    }
    let page_size = db.pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))?;
    let pages = db.pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))?;
    let free = db.pragma_query_value(None, "freelist_count", |row| row.get::<_, i64>(0))?;
    let maximum = db.pragma_query_value(None, "max_page_count", |row| row.get::<_, i64>(0))?;
    if pages - free >= maximum.min(budget / page_size) {
        return Ok(false);
    }
    let upgraded = upgrade_schema(db, budget);
    cancel.check()?;
    match upgraded {
        Ok(()) => Ok(true),
        Err(error) if sqlite_full(error.as_ref()) => Ok(false),
        Err(error) => Err(error),
    }
}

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
    Code,
    Log,
}

impl Kind {
    const RESEARCH: [i64; 4] = [
        Self::Note as i64,
        Self::Pdf as i64,
        Self::Code as i64,
        Self::Log as i64,
    ];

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

    /// Classify document sources for explicitly authorized Knowledge research.
    pub fn of_research_path(path: &Path) -> Option<Self> {
        if supports_code(path) {
            Some(Self::Code)
        } else if supports_log(path) {
            Some(Self::Log)
        } else {
            Self::of_path(path).filter(|kind| matches!(kind, Self::Note | Self::Pdf))
        }
    }

    fn from_sql(raw: i64) -> rusqlite::Result<Self> {
        match raw {
            1 => Ok(Self::Image),
            2 => Ok(Self::Music),
            3 => Ok(Self::Note),
            4 => Ok(Self::Video),
            5 => Ok(Self::Pdf),
            6 => Ok(Self::Code),
            7 => Ok(Self::Log),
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

    /// Persistent discriminator for derived data tied to this exact generation.
    pub fn revision_key(&self) -> [u8; 32] {
        let mut key = [0; 32];
        key[..16].copy_from_slice(&self.incarnation);
        key[16..24].copy_from_slice(&self.id.to_le_bytes());
        key[24..].copy_from_slice(&self.generation.to_le_bytes());
        key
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

    /// Markdown owns authored tags. Other indexed file types use workspace tags.
    pub fn is_markdown(&self) -> bool {
        self.kind == Kind::Note && is_markdown(&self.relative)
    }

    pub fn pdf_coverage(&self) -> Option<PdfCoverage> {
        self.pdf_coverage
    }

    pub fn version_key(&self) -> [u8; 56] {
        self.version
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

#[derive(Clone, Debug)]
pub struct ReferenceSearchHit {
    pub hit: Hit,
    pub kind: ReferenceKind,
    pub id: String,
    pub range: Range<usize>,
}

fn reference_kind_sql(kind: ReferenceKind) -> i64 {
    match kind {
        ReferenceKind::Excerpt => 1,
        ReferenceKind::Note => 2,
    }
}

fn reference_kind_from_sql(kind: i64) -> rusqlite::Result<ReferenceKind> {
    match kind {
        1 => Ok(ReferenceKind::Excerpt),
        2 => Ok(ReferenceKind::Note),
        _ => Err(rusqlite::Error::InvalidQuery),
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
    pub pdf_unavailable: usize,
    pub pdf_partial: usize,
    pub pdf_no_text: usize,
    pub pdf_text_pages: usize,
}

struct Permit;

impl Permit {
    fn acquire() -> Result<Self> {
        #[allow(
            deprecated,
            reason = "MSRV 1.92 predates AtomicUsize::try_update; preserve the bounded atomic update"
        )]
        let acquired = ACTIVE_SCANS.fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
            (active < 2).then_some(active + 1)
        });
        acquired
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
    let folded = folded_search_text(relative, &filename, &title, &fields.detail, &fields.body);
    (title, fields.detail, folded, fields.enriched)
}

fn folded_search_text(
    relative: &Path,
    filename: &str,
    title: &str,
    detail: &str,
    body: &str,
) -> String {
    format!(
        "{filename}\n{}\n{title}\n{detail}\n{body}",
        relative.to_string_lossy()
    )
    .to_lowercase()
}

struct ResearchPayload {
    title: String,
    detail: String,
    folded: String,
    enriched: bool,
    coverage: Option<PdfCoverage>,
    pages: Vec<extract::pdf::PdfPage>,
    references: Option<Vec<StoredReference>>,
    tags: BTreeSet<String>,
    names: Vec<research_relevance::NameKey>,
}

#[derive(Clone, Copy, Default)]
struct ResearchPayloadSize {
    total: i64,
    pdf: i64,
    references: Option<i64>,
}

struct StoredReference {
    kind: ReferenceKind,
    id: String,
    range: Range<usize>,
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
        })
}

impl ResearchPayload {
    fn size(&self, relative: &[u8]) -> ResearchPayloadSize {
        let pdf = self.pages.iter().map(|page| page.text.len()).sum::<usize>();
        let references = self.references.as_ref().map(|references| {
            // Charge the stamp and fixed-size fields as well as each target.
            72 + references
                .iter()
                .map(|entry| entry.id.len() + 32)
                .sum::<usize>()
                + self
                    .tags
                    .iter()
                    .map(|tag| tag.len() * 2 + 32)
                    .sum::<usize>()
        });
        ResearchPayloadSize {
            total: (relative.len()
                + self.title.len()
                + self.detail.len()
                + self.folded.len()
                + pdf
                + self
                    .names
                    .iter()
                    .map(|name| 2 * relative.len() + 2 * name.key.len() + 64)
                    .sum::<usize>()
                + references.unwrap_or(0)) as i64,
            pdf: pdf as i64,
            references: references.map(|bytes| bytes as i64),
        }
    }

    fn extract(
        kind: Kind,
        relative: &Path,
        source: PreviewSource,
        cancel: &Cancellation,
    ) -> Option<Self> {
        let file_bytes = source.version().byte_len();
        let markdown = kind == Kind::Note && is_markdown(relative);
        let mut tags = BTreeSet::new();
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
        } else if markdown {
            let (fields, authored_tags) = extract::research_markdown(source, cancel)?;
            tags = authored_tags;
            (fields, None, Vec::new())
        } else {
            let fields = if matches!(kind, Kind::Note | Kind::Code | Kind::Log) {
                extract::research_text(kind, source, cancel)?
            } else {
                extract::extract(kind, source, cancel)
            };
            if !fields.enriched {
                return None;
            }
            (fields, None, Vec::new())
        };
        let references = markdown.then(|| {
            let body = &fields.body;
            // A cutoff must not turn a partial line into a complete Markdown reference.
            let source = if body.len() as u64 == file_bytes {
                body.as_str()
            } else {
                &body[..body.rfind('\n').map_or(0, |offset| offset + 1)]
            };
            jwm_markdown::references::links(source)
                .into_iter()
                .map(|link| StoredReference {
                    kind: link.kind,
                    id: link.id.into(),
                    range: link.range,
                })
                .collect()
        });
        let names = research_relevance::name_keys(relative, &fields.source_title);
        let (title, detail, folded, enriched) = search_fields(relative, fields);
        Some(Self {
            title,
            detail,
            folded,
            enriched,
            coverage,
            pages,
            references,
            tags,
            names,
        })
    }
}

struct ResearchStage<'conn> {
    previous: Statement<'conn>,
    write: Statement<'conn>,
    write_page: Statement<'conn>,
    write_reference: Statement<'conn>,
    write_tag: Statement<'conn>,
    write_name: Statement<'conn>,
    eligible: usize,
    bytes: usize,
    summary: Scan,
}

impl<'conn> ResearchStage<'conn> {
    fn new(db: &'conn Connection) -> Result<Self> {
        Ok(Self {
            previous: db.prepare(
                "SELECT length(CAST(d.title AS BLOB)) + length(CAST(d.detail AS BLOB))
                        + length(CAST(d.folded AS BLOB)) + length(d.relative)
                        + COALESCE(p.text_bytes, 0) + COALESCE(rs.payload_bytes, 0) + ks.payload_bytes,
                        p.page_count,p.examined_pages,p.text_pages,p.truncated
                 FROM docs d LEFT JOIN research_pdf p ON p.document_id=d.id
                 LEFT JOIN research_reference_sets rs ON rs.document_id=d.id
                      AND rs.file_version=d.version AND rs.extractor_version=?
                 JOIN research_key_sets ks ON ks.document_id=d.id AND ks.file_version=d.version
                 JOIN research_relevance_roots rr ON rr.root_id=d.root_id
                      AND rr.extractor_version=? AND rr.generation=?
                 WHERE d.root_id=? AND d.relative=? AND d.version=? AND d.kind=? AND d.enriched=1
                 AND (d.kind!=5 OR p.page_count IS NOT NULL)
                 AND (?=0 OR rs.document_id IS NOT NULL)",
            )?,
            write: db.prepare(
                "INSERT INTO research_stage(relative,parent,item,version,kind,title,detail,folded,enriched,
                   page_count,examined_pages,text_pages,pdf_truncated,pdf_bytes,reference_bytes)
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )?,
            write_page: db.prepare("INSERT INTO research_stage_pages(relative,page,plain) VALUES (?,?,?)")?,
            write_reference: db.prepare(
                "INSERT INTO research_stage_references(relative,kind,target,byte_start,byte_end)
                 VALUES (?,?,?,?,?)",
            )?,
            write_tag: db.prepare("INSERT INTO research_stage_tags(relative,tag) VALUES (?,?)")?,
            write_name: db.prepare("INSERT INTO research_stage_names(relative,field,key) VALUES (?,?,?)")?,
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
        let Some(kind) = Kind::of_research_path(entry.relative) else {
            return Ok(());
        };
        if entry.kind != FileKind::Regular {
            return Ok(());
        }
        self.eligible += 1;
        if self.eligible > MAX_RESEARCH_DOCS {
            return Err(ResearchLimit::Documents.into());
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
                params![
                    REFERENCE_EXTRACTOR_REVISION,
                    RELEVANCE_EXTRACTOR_REVISION,
                    snapshot.generation,
                    snapshot.id,
                    relative,
                    version.as_slice(),
                    kind as i64,
                    is_markdown(entry.relative),
                ],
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
        let mut size = ResearchPayloadSize::default();
        let coverage = if let Some((bytes, coverage)) = previous {
            self.bytes += bytes;
            self.summary.reused += 1;
            coverage
        } else if let Some(payload) = &payload {
            size = payload.size(relative);
            self.bytes += size.total as usize;
            payload.coverage
        } else {
            unreachable!("a verified research entry has a prior or staged payload");
        };
        if self.bytes > MAX_RESEARCH_BYTES {
            return Err(ResearchLimit::Payload.into());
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
            size.pdf,
            size.references,
        ])?;
        if let Some(payload) = payload {
            for page in payload.pages {
                cancel.check()?;
                self.write_page
                    .execute(params![relative, page.page, page.text])?;
            }
            for entry in payload.references.into_iter().flatten() {
                cancel.check()?;
                self.write_reference.execute(params![
                    relative,
                    reference_kind_sql(entry.kind),
                    entry.id,
                    entry.range.start as u32,
                    entry.range.end as u32,
                ])?;
            }
            for tag in payload.tags {
                cancel.check()?;
                self.write_tag.execute(params![relative, tag])?;
            }
            for name in payload.names {
                cancel.check()?;
                self.write_name
                    .execute(params![relative, name.field as i64, name.key])?;
            }
        }
        self.summary.indexed += 1;
        Ok(())
    }
}

pub struct Store(Connection);

#[derive(Clone, Copy)]
enum SearchMode<'a> {
    Ordinary,
    Research {
        filter: TagFilter<'a>,
        exclude_exact_key: Option<&'a str>,
        exclude_exact_tag: Option<&'a str>,
        phrase: Option<PhraseFilter<'a>>,
    },
}

impl<'a> SearchMode<'a> {
    fn tag_filter(self) -> TagFilter<'a> {
        match self {
            Self::Ordinary => TagFilter::default(),
            Self::Research { filter, .. } => filter,
        }
    }

    fn excluded_name(self) -> Option<&'a str> {
        match self {
            Self::Ordinary => None,
            Self::Research {
                exclude_exact_key, ..
            } => exclude_exact_key,
        }
    }

    fn excluded_tag(self) -> Option<&'a str> {
        match self {
            Self::Ordinary => None,
            Self::Research {
                exclude_exact_tag, ..
            } => exclude_exact_tag,
        }
    }

    fn phrase_filter(self) -> Option<PhraseFilter<'a>> {
        match self {
            Self::Ordinary => None,
            Self::Research { phrase, .. } => phrase,
        }
    }
}

#[derive(Clone, Copy)]
enum PhraseFilter<'a> {
    Only(&'a str),
    Exclude(&'a str),
}

#[derive(Clone, Copy, Default)]
struct TagFilter<'a> {
    tags: &'a [String],
    include_non_markdown: bool,
}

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
        let mut conn = if create {
            Connection::open(path)?
        } else {
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?
        };
        conn.busy_timeout(Duration::from_millis(750))?;
        question_tokens::register(&conn)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        initialize_schema(&mut conn, MAX_RESEARCH_CATALOG_BYTES)?;
        Ok(Self(conn))
    }

    /// A bounded upgrade can leave Porter disabled on a valid older catalog.
    /// The prior literal index remains available until an explicit rebuild retries.
    pub fn english_question_available(&self) -> Result<bool> {
        english_question_available(&self.0)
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

    /// Build a research catalog of up to 120,000 Markdown, text, PDF, code and log documents
    /// under one root, visiting at most 160,000 names and 16,384 directories.
    /// The indexed payload is capped at 768 MiB. SQLite database pages are capped
    /// at 1 GiB for disposable staging and 4 GiB for the catalog. SQLite may also
    /// use a journal while committing. A previous generation stays queryable
    /// until the new generation passes enumeration, extraction and authorization.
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
        // Before the first extraction, reject trees that cannot fit a
        // complete walk. Staging their bodies would create up to a GiB of
        // disposable SQLite data. The real walk still checks for races.
        if !snapshot.is_indexed() {
            let mut documents = 0;
            let summary = visit_local_index(
                &root.path,
                root.identity,
                RESEARCH_WALK_OPTIONS,
                cancel,
                |entry| {
                    if entry.kind == FileKind::Regular
                        && Kind::of_research_path(entry.relative).is_some()
                    {
                        documents += 1;
                    }
                },
            )?;
            if summary.limit_reached {
                return Err(ResearchLimit::Traversal.into());
            }
            if documents > MAX_RESEARCH_DOCS {
                return Err(ResearchLimit::Documents.into());
            }
        }
        self.0.pragma_update(None, "temp_store", "FILE")?;
        self.0
            .pragma_update(Some("temp"), "cache_size", -16 * 1024)?;
        limit_database(&self.0, "temp", MAX_RESEARCH_STAGE_BYTES)?;
        self.0.execute_batch(include_str!("research-stage.sql"))?;
        let result = self
            .stage_research(&snapshot, cancel)
            .and_then(|(summary, bytes)| {
                let previous_limit = limit_database(&self.0, "main", MAX_RESEARCH_CATALOG_BYTES)?;
                let published = self.publish_research(
                    &snapshot,
                    (summary.indexed, bytes),
                    cancel,
                    before_publish,
                );
                let _ = self
                    .0
                    .pragma_update(Some("main"), "max_page_count", previous_limit);
                published.map(|()| summary)
            });
        // Staging is private to this connection and disposable after either outcome.
        let _ = self.0.execute_batch(
            "DROP TABLE temp.research_stage_pages;
             DROP TABLE temp.research_stage_references;
             DROP TABLE temp.research_stage_tags;
             DROP TABLE temp.research_stage_names;
             DROP TABLE temp.research_stage;
             DROP TABLE temp.research_stage_root;",
        );
        let summary = result?;
        // Publication already succeeded. An optional postings retry must not
        // turn that committed source refresh into a reported failure.
        let _ = retry_english_question_index(&mut self.0, MAX_RESEARCH_CATALOG_BYTES, cancel);
        Ok(summary)
    }

    fn stage_research(&mut self, snapshot: &Scope, cancel: &Cancellation) -> Result<(Scan, usize)> {
        let transaction = self.0.transaction()?;
        let summary = {
            let mut stage = ResearchStage::new(&transaction)?;
            let stop = Cancellation::default();
            let mut failure = None;
            let outcome = visit_local_index(
                &snapshot.root.path,
                snapshot.root.identity,
                RESEARCH_WALK_OPTIONS,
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
            let summary = outcome?;
            if summary.limit_reached {
                return Err(ResearchLimit::Traversal.into());
            }
            if summary.incomplete {
                return Err(
                    "Research root exceeds the traversal budget or has unreadable directories"
                        .into(),
                );
            }
            (stage.summary, stage.bytes)
        };
        transaction.commit()?;
        Ok(summary)
    }

    fn publish_research(
        &mut self,
        snapshot: &Scope,
        size: (usize, usize),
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
            "INSERT INTO research_stage_root(id,reference_extractor,relevance_extractor) VALUES (?,?,?)",
            params![snapshot.id, REFERENCE_EXTRACTOR_REVISION, RELEVANCE_EXTRACTOR_REVISION],
        )?;
        tx.execute(
            "DELETE FROM docs WHERE root_id=? AND relative NOT IN (SELECT relative FROM research_stage)",
            [snapshot.id],
        )?;
        upgrade_content_terms_update(&tx)?;
        tx.execute_batch(include_str!("research-publish.sql"))?;
        tx.execute(
            "INSERT INTO research_catalog_size(root_id,documents,payload_bytes)
             VALUES (?,?,?) ON CONFLICT(root_id) DO UPDATE SET
               documents=excluded.documents,payload_bytes=excluded.payload_bytes",
            params![snapshot.id, size.0 as i64, size.1 as i64],
        )?;
        // A newer enqueue advances generation, so this full snapshot can only
        // clear work that was already covered when its scan began.
        tx.execute("DELETE FROM research_work WHERE root_id=?", [snapshot.id])?;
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
                "SELECT title,detail,folded FROM docs WHERE root_id=? AND relative=? AND version=? AND kind=? AND enriched=1",
                params![snapshot.id, relative.as_os_str().as_bytes(), version.as_slice(), kind as i64],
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
        upgrade_content_terms_update(&tx)?;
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
        let (hits, has_more) = self.search_hits(
            query,
            kind,
            None,
            None,
            SEARCH_RESULT_LIMIT,
            SearchMode::Ordinary,
        )?;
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
        let (hits, has_more) = self.search_hits(
            query,
            kind,
            Some(&scopes),
            None,
            SEARCH_RESULT_LIMIT,
            SearchMode::Ordinary,
        )?;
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
        self.search_scope(
            scope,
            query,
            kind,
            after_relative,
            limit,
            SearchMode::Ordinary,
        )
    }

    /// Search a research snapshot, yielding one hit per matching research document.
    /// Quoted phrases are literal, and the raw path key is exclusive.
    pub fn search_research_scope_page(
        &self,
        scope: &Scope,
        query: &str,
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_research_scope_page_kind(scope, query, None, after_relative, limit)
    }

    /// Apply a research source kind to the same scoped, raw-path continuation.
    pub fn search_research_scope_page_kind(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_research_scope_page_with_tags(scope, query, kind, &[], after_relative, limit)
    }

    /// Intersect exact authored tags with a lexical query, kind and continuation.
    /// `None` also covers a current catalog that still needs a tag extraction pass.
    pub fn search_research_scope_page_with_tags(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        tags: &[String],
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_tag_filter(
            scope,
            query,
            kind,
            after_relative,
            limit,
            TagFilter {
                tags,
                include_non_markdown: false,
            },
        )
    }

    /// Keep authored matches and non-Markdown candidates in one ordered page.
    /// The caller checks workspace tags for each non-Markdown candidate.
    pub fn search_research_scope_page_with_tag_candidates(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        tags: &[String],
        after_relative: Option<&Path>,
        limit: usize,
    ) -> Result<Option<Search>> {
        self.search_tag_filter(
            scope,
            query,
            kind,
            after_relative,
            limit,
            TagFilter {
                tags,
                include_non_markdown: true,
            },
        )
    }

    fn search_tag_filter(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        after_relative: Option<&Path>,
        limit: usize,
        filter: TagFilter<'_>,
    ) -> Result<Option<Search>> {
        let tags = normalized_tags(kind, filter)?;
        self.search_scope(
            scope,
            query,
            kind,
            after_relative,
            limit,
            SearchMode::Research {
                filter: TagFilter {
                    tags: &tags,
                    ..filter
                },
                exclude_exact_key: None,
                exclude_exact_tag: None,
                phrase: None,
            },
        )
    }

    /// Locate a candidate from another derived index by its exact raw relative path.
    /// The caller still has to confirm its descriptor and indexed version.
    pub fn research_hit_at(&self, scope: &Scope, relative: &Path) -> Result<Option<Hit>> {
        self.research_hit_at_with_tags(scope, relative, &[])
    }

    /// Require authored Markdown tags when resolving a derived-index candidate.
    /// Tag metadata must belong to the same published research generation.
    pub fn research_hit_at_with_tags(
        &self,
        scope: &Scope,
        relative: &Path,
        tags: &[String],
    ) -> Result<Option<Hit>> {
        self.research_hit_at_with_constraints(scope, relative, tags, &[])
    }

    /// Require exact case-folded quoted spans in the same published file.
    /// The caller still verifies source authorization and the returned version.
    pub fn research_hit_at_with_constraints(
        &self,
        scope: &Scope,
        relative: &Path,
        tags: &[String],
        required_phrases: &[String],
    ) -> Result<Option<Hit>> {
        if required_phrases.iter().any(|phrase| phrase.is_empty())
            || required_phrases.iter().map(String::len).sum::<usize>() > SEARCH_QUERY_MAX_BYTES * 3
        {
            return Err("Invalid required phrase query".into());
        }
        if !self.scope_current(scope)?
            || (!tags.is_empty()
                && (!is_markdown(relative) || !self.authored_metadata_current(scope)?))
        {
            return Ok(None);
        }
        let [note, pdf, code, log] = Kind::RESEARCH;
        let mut sql = format!(
            "SELECT {HIT_COLUMNS} FROM docs d JOIN roots r ON r.id=d.root_id
                     LEFT JOIN research_pdf p ON p.document_id=d.id
                     WHERE d.root_id=? AND r.incarnation=? AND r.generation=? AND d.relative=?
                       AND d.kind IN (?,?,?,?) AND NOT EXISTS (SELECT 1 FROM research_work w
                           WHERE w.root_id=d.root_id AND w.relative=d.relative)"
        );
        let filter = TagFilter {
            tags,
            include_non_markdown: false,
        };
        let tags = normalized_tags(None, filter)?;
        let mut args = vec![
            Value::Integer(scope.id),
            Value::Blob(scope.incarnation.to_vec()),
            Value::Integer(scope.generation),
            Value::Blob(relative.as_os_str().as_bytes().into()),
            Value::Integer(note),
            Value::Integer(pdf),
            Value::Integer(code),
            Value::Integer(log),
        ];
        append_tag_checks(
            &mut sql,
            &mut args,
            TagFilter {
                tags: &tags,
                ..filter
            },
            false,
        );
        for phrase in required_phrases {
            sql.push_str(" AND instr(d.folded,?)>0");
            args.push(Value::Text(phrase.to_lowercase()));
        }
        let hit = self
            .0
            .prepare(&sql)?
            .query_row(params_from_iter(args), hit)
            .optional()?;
        if self.scope_current(scope)? {
            Ok(hit)
        } else {
            Ok(None)
        }
    }

    fn search_scope(
        &self,
        scope: &Scope,
        query: &str,
        kind: Option<Kind>,
        after_relative: Option<&Path>,
        limit: usize,
        mode: SearchMode<'_>,
    ) -> Result<Option<Search>> {
        if !(1..=SEARCH_RESULT_LIMIT).contains(&limit) {
            return Err("Invalid content search page size".into());
        }
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err("Content query is longer than 256 bytes".into());
        }
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        if !mode.tag_filter().tags.is_empty() {
            if kind.is_some_and(|kind| kind != Kind::Note) {
                return Ok(Some(Search {
                    hits: Vec::new(),
                    has_more: false,
                    roots: vec![scope.root.clone()],
                }));
            }
            if !self.authored_metadata_current(scope)? {
                return Ok(None);
            }
        }
        let after = after_relative.map(|relative| (scope.root.path.as_path(), relative));
        let (hits, has_more) = self.search_hits(
            query,
            kind,
            Some(std::slice::from_ref(scope)),
            after,
            limit,
            mode,
        )?;
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        Ok(Some(Search {
            hits,
            has_more,
            roots: vec![scope.root.clone()],
        }))
    }

    fn scope_current(&self, scope: &Scope) -> Result<bool> {
        Ok(scope.is_indexed()
            && validate_root(&scope.root).is_ok()
            && self.scope_at(&scope.root.path)?.as_ref() == Some(scope))
    }

    /// `None` means the scope expired. A live scope reports whether its authored
    /// tag metadata has been extracted by this version of the catalog.
    pub fn research_tags_current(&self, scope: &Scope) -> Result<Option<bool>> {
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        let current = self.authored_metadata_current(scope)?;
        Ok(self.scope_current(scope)?.then_some(current))
    }

    fn authored_metadata_current(&self, scope: &Scope) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM research_reference_roots
             WHERE root_id=? AND generation=? AND extractor_version=?)",
            params![scope.id, scope.generation, REFERENCE_EXTRACTOR_REVISION],
            |row| row.get::<_, bool>(0),
        )?)
    }

    /// Fetch authored reference occurrences from one exact research generation.
    /// Each range addresses original Markdown UTF-8 bytes for the returned hit.
    /// Use `confirm` before using those offsets in a live file. `None` means the
    /// scope expired or needs a research rebuild to supply this extractor's rows.
    /// The caller can request one extra row to detect truncation.
    pub fn research_references(
        &self,
        scope: &Scope,
        note_id: Option<&str>,
        excerpt_ids: &[&str],
        limit: usize,
    ) -> Result<Option<Vec<ReferenceSearchHit>>> {
        if !(1..=REFERENCE_SEARCH_LIMIT).contains(&limit)
            || excerpt_ids.len() > REFERENCE_TARGET_LIMIT
            || note_id
                .into_iter()
                .chain(excerpt_ids.iter().copied())
                .any(|id| !jwm_markdown::references::valid_id(id))
        {
            return Err("Invalid research reference query".into());
        }
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        if !self.authored_metadata_current(scope)? {
            return Ok(None);
        }
        if note_id.is_none() && excerpt_ids.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let mut sql = String::from(
            "SELECT r.id,r.incarnation,r.generation,r.path,r.identity,d.relative,
                    d.parent,d.item,d.version,d.kind,d.title,d.detail,d.id,
                    ref.kind,ref.target,ref.byte_start,ref.byte_end
             FROM research_references ref
             JOIN research_reference_sets rs ON rs.document_id=ref.document_id
             JOIN docs d ON d.id=rs.document_id AND d.version=rs.file_version
             JOIN roots r ON r.id=d.root_id
             WHERE r.id=? AND r.incarnation=? AND r.generation=? AND rs.extractor_version=?
               AND NOT EXISTS (SELECT 1 FROM research_work w
                               WHERE w.root_id=d.root_id AND w.relative=d.relative)
               AND d.kind=? AND ((ref.kind=? AND ref.target=?)",
        );
        let mut args = vec![
            Value::Integer(scope.id),
            Value::Blob(scope.incarnation.to_vec()),
            Value::Integer(scope.generation),
            Value::Integer(REFERENCE_EXTRACTOR_REVISION),
            Value::Integer(Kind::Note as i64),
            Value::Integer(reference_kind_sql(ReferenceKind::Note)),
            note_id.map_or(Value::Null, |id| Value::Text(id.into())),
        ];
        if !excerpt_ids.is_empty() {
            sql.push_str(" OR (ref.kind=? AND ref.target IN (");
            args.push(Value::Integer(reference_kind_sql(ReferenceKind::Excerpt)));
            for (position, id) in excerpt_ids.iter().enumerate() {
                if position > 0 {
                    sql.push(',');
                }
                sql.push('?');
                args.push(Value::Text((*id).into()));
            }
            sql.push_str("))");
        }
        sql.push_str(
            ") ORDER BY d.relative,ref.byte_start,ref.byte_end,ref.kind,ref.target LIMIT ?",
        );
        args.push(Value::Integer(limit as i64));
        let hits = self
            .0
            .prepare(&sql)?
            .query_map(params_from_iter(args), |row| {
                Ok(ReferenceSearchHit {
                    hit: hit(row)?,
                    kind: reference_kind_from_sql(row.get(13)?)?,
                    id: row.get(14)?,
                    range: (row.get::<_, u32>(15)? as usize)..(row.get::<_, u32>(16)? as usize),
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if !self.scope_current(scope)? {
            return Ok(None);
        }
        Ok(Some(hits))
    }

    fn search_hits(
        &self,
        query: &str,
        kind: Option<Kind>,
        scopes: Option<&[Scope]>,
        after: Option<(&Path, &Path)>,
        limit: usize,
        mode: SearchMode<'_>,
    ) -> Result<(Vec<Hit>, bool)> {
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err("Content query is longer than 256 bytes".into());
        }
        if scopes.is_some_and(|scopes| scopes.is_empty()) {
            return Ok((Vec::new(), false));
        }
        let research = matches!(mode, SearchMode::Research { .. });
        let filter = mode.tag_filter();
        let terms = if let Some(PhraseFilter::Only(phrase)) = mode.phrase_filter() {
            vec![phrase.to_owned()]
        } else if research {
            research_terms(query)
        } else {
            query
                .to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        };
        let research_scope = match scopes {
            Some([scope]) if research => Some(scope),
            _ => None,
        };
        let tag_prefilter =
            terms.is_empty() && !filter.include_non_markdown && !filter.tags.is_empty();
        // Small catalogs fit entirely in the nearby window. Sparse matches
        // would scan those bodies once here and again in the indexed fallback.
        if let Some(scope) = research_scope
            && (tag_prefilter
                || (!query.contains('\0') && terms.iter().any(|term| term.chars().count() >= 3)))
            && self.0.query_row(
                "SELECT coalesce((SELECT documents FROM research_catalog_size WHERE root_id=?),0) > ?",
                params![scope.id, RESEARCH_NEARBY_DOCS],
                |row| row.get::<_, bool>(0),
            )?
        {
            let mut nearby = self.search_research_nearby(
                scope,
                &terms,
                kind,
                mode,
                after.map(|(_, relative)| relative),
                limit + 1,
            )?;
            if nearby.len() > limit {
                nearby.truncate(limit);
                return Ok((nearby, true));
            }
        }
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
        let tag_prefilter =
            long.is_empty() && !filter.include_non_markdown && !filter.tags.is_empty();
        let from = if tag_prefilter {
            "research_tags first_tag JOIN docs d ON d.id=first_tag.document_id"
        } else if long.is_empty() {
            "docs d"
        } else {
            "content_terms CROSS JOIN docs d ON d.id=content_terms.rowid"
        };
        let mut sql = format!(
            "SELECT {HIT_COLUMNS} FROM {from} JOIN roots r ON r.id=d.root_id
             LEFT JOIN research_pdf p ON p.document_id=d.id WHERE 1"
        );
        if !long.is_empty() {
            sql.push_str(" AND content_terms MATCH ?");
            args.push(Value::Text(long.join(" AND ")));
        }
        if tag_prefilter {
            sql.push_str(" AND first_tag.tag=?");
            args.push(Value::Text(filter.tags[0].clone()));
        }
        append_tag_checks(&mut sql, &mut args, filter, tag_prefilter);
        research_relevance::append_name_exclusion(&mut sql, &mut args, mode.excluded_name());
        research_relevance::append_exact_tag_exclusion(&mut sql, &mut args, mode.excluded_tag());
        research_relevance::append_phrase_filter(&mut sql, &mut args, mode.phrase_filter());
        for term in short {
            sql.push_str(" AND instr(d.folded,?) > 0");
            args.push(Value::Text(term));
        }
        if let Some(kind) = kind {
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        } else if research {
            sql.push_str(" AND d.kind IN (?,?,?,?)");
            args.extend(Kind::RESEARCH.map(Value::Integer));
        }
        if research {
            sql.push_str(
                " AND NOT EXISTS (SELECT 1 FROM research_work w
                                  WHERE w.root_id=d.root_id AND w.relative=d.relative)",
            );
        }
        if let Some(scope) = research_scope {
            sql.push_str(" AND r.id=? AND r.incarnation=? AND r.generation=?");
            args.push(Value::Integer(scope.id));
            args.push(Value::Blob(scope.incarnation.to_vec()));
            args.push(Value::Integer(scope.generation));
        } else if let Some(scopes) = scopes {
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
            if research {
                sql.push_str(" AND d.relative > ?");
            } else {
                sql.push_str(" AND (r.path,d.relative) > (?,?)");
                args.push(Value::Blob(root.as_os_str().as_bytes().to_vec()));
            }
            args.push(Value::Blob(relative.as_os_str().as_bytes().to_vec()));
        }
        sql.push_str(if research {
            " ORDER BY d.relative LIMIT ?"
        } else {
            " ORDER BY r.path,d.relative LIMIT ?"
        });
        args.push(Value::Integer((limit + 1) as i64));
        let mut stmt = self.0.prepare(&sql)?;
        let mut hits = stmt
            .query_map(params_from_iter(args), hit)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = hits.len() > limit;
        hits.truncate(limit);
        Ok((hits, has_more))
    }

    fn search_research_nearby(
        &self,
        scope: &Scope,
        terms: &[String],
        kind: Option<Kind>,
        mode: SearchMode<'_>,
        after: Option<&Path>,
        limit: usize,
    ) -> Result<Vec<Hit>> {
        // A broad trigram or exact tag match can read its entire posting list
        // to order by path. A full bounded raw-path prefix is already the exact
        // page; sparse queries fall back to the relevant posting index.
        let mut sql = format!(
            "WITH nearby AS MATERIALIZED (
                SELECT d.id,d.relative FROM docs d
                WHERE d.root_id=? AND d.relative>? AND d.kind IN (?,?,?,?)
                  AND NOT EXISTS (SELECT 1 FROM research_work w
                                  WHERE w.root_id=d.root_id AND w.relative=d.relative)
                ORDER BY d.relative LIMIT ?
             )
             SELECT {HIT_COLUMNS} FROM nearby n JOIN docs d ON d.id=n.id
             JOIN roots r ON r.id=d.root_id LEFT JOIN research_pdf p ON p.document_id=d.id
             WHERE r.incarnation=? AND r.generation=?",
        );
        let mut args = vec![
            Value::Integer(scope.id),
            Value::Blob(after.map_or_else(Vec::new, |path| path.as_os_str().as_bytes().into())),
        ];
        args.extend(Kind::RESEARCH.map(Value::Integer));
        args.extend([
            Value::Integer(RESEARCH_NEARBY_DOCS),
            Value::Blob(scope.incarnation.to_vec()),
            Value::Integer(scope.generation),
        ]);
        if let Some(kind) = kind {
            // Apply this to the bounded path prefix so a rare kind cannot make
            // the fast path scan the whole catalog before falling back to FTS.
            sql.push_str(" AND d.kind=?");
            args.push(Value::Integer(kind as i64));
        }
        append_tag_checks(&mut sql, &mut args, mode.tag_filter(), false);
        research_relevance::append_name_exclusion(&mut sql, &mut args, mode.excluded_name());
        research_relevance::append_exact_tag_exclusion(&mut sql, &mut args, mode.excluded_tag());
        research_relevance::append_phrase_filter(&mut sql, &mut args, mode.phrase_filter());
        for term in terms {
            sql.push_str(" AND instr(d.folded,?) > 0");
            args.push(Value::Text(term.clone()));
        }
        sql.push_str(" ORDER BY n.relative LIMIT ?");
        args.push(Value::Integer(limit as i64));
        Ok(self
            .0
            .prepare(&sql)?
            .query_map(params_from_iter(args), hit)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Read bounded, cached PDF page text for the selected hit's catalog generation.
    /// Use `confirm` and then current PDF extraction before displaying or capturing evidence.
    pub fn indexed_pdf_pages(&self, hit: &Hit) -> Result<Vec<IndexedPdfPage>> {
        self.indexed_pdf_text(hit, None)
    }

    /// Read the canonical text of one physical PDF page at the hit's catalog generation.
    /// Use `confirm` before relying on these cached bytes as source evidence.
    pub fn indexed_pdf_page(&self, hit: &Hit, page: u32) -> Result<Option<IndexedPdfPage>> {
        Ok(self.indexed_pdf_text(hit, Some(page))?.pop())
    }

    fn indexed_pdf_text(&self, hit: &Hit, page: Option<u32>) -> Result<Vec<IndexedPdfPage>> {
        if hit.kind != Kind::Pdf {
            return Ok(Vec::new());
        }
        let root = &hit.scope.root;
        let verify = || -> Result<()> {
            validate_root(root)?;
            if self.scope_at(&root.path)?.as_ref() != Some(&hit.scope)
                || self.hit_is_pending(hit.scope.id, &hit.relative)?
            {
                return Err("Content index result has expired".into());
            }
            Ok(())
        };
        verify()?;
        let pages = self
            .0
            .prepare(
                "SELECT p.page,p.plain FROM research_pdf_pages p JOIN docs d ON d.id=p.document_id
             WHERE d.id=? AND d.root_id=? AND d.relative=? AND d.version=?
             AND (?5 IS NULL OR p.page=?5) ORDER BY p.page",
            )?
            .query_map(
                params![
                    hit.document_id,
                    hit.scope.id,
                    hit.relative.as_os_str().as_bytes(),
                    hit.version.as_slice(),
                    page,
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
            || (Kind::of_path(&hit.relative) != Some(hit.kind)
                && Kind::of_research_path(&hit.relative) != Some(hit.kind))
            || self.hit_is_pending(hit.scope.id, &hit.relative)?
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
        if self.scope_at(&root.path)?.as_ref() != Some(&hit.scope) {
            return Err("Content index result has expired".into());
        }
        Ok(current)
    }
}

fn normalized_tags(kind: Option<Kind>, filter: TagFilter<'_>) -> Result<Vec<String>> {
    if kind.is_some_and(|kind| !Kind::RESEARCH.contains(&(kind as i64))) {
        return Err("Unsupported research source format".into());
    }
    if filter.tags.len() > 64
        || filter
            .tags
            .iter()
            .any(|tag| tag.len() > 512 || !jwm_markdown::metadata::valid_tag(tag))
    {
        return Err("Invalid authored tag query".into());
    }
    let tags: BTreeSet<_> = filter.tags.iter().map(|tag| tag.to_lowercase()).collect();
    if tags
        .iter()
        .any(|tag| !jwm_markdown::metadata::valid_tag(tag))
    {
        return Err("Invalid authored tag query".into());
    }
    if filter.include_non_markdown && kind.is_some_and(|kind| kind != Kind::Note) {
        return Ok(Vec::new());
    }
    Ok(tags.into_iter().collect())
}

fn append_tag_checks(
    sql: &mut String,
    args: &mut Vec<Value>,
    filter: TagFilter<'_>,
    tag_prefilter: bool,
) {
    if filter.tags.is_empty() {
        return;
    }
    sql.push_str(if filter.include_non_markdown {
        " AND (NOT "
    } else {
        " AND "
    });
    sql.push_str(
        "EXISTS (SELECT 1 FROM research_reference_sets rs WHERE rs.document_id=d.id
                 AND rs.file_version=d.version AND rs.extractor_version=?)",
    );
    args.push(Value::Integer(REFERENCE_EXTRACTOR_REVISION));
    if filter.include_non_markdown {
        sql.push_str(" OR (1");
    }
    for tag in filter.tags.iter().skip(usize::from(tag_prefilter)) {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM research_tags t WHERE t.document_id=d.id AND t.tag=?)",
        );
        args.push(Value::Text(tag.clone()));
    }
    if filter.include_non_markdown {
        sql.push_str("))");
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

fn hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<Hit> {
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
    use std::sync::Mutex;

    static INDEX_FIXTURE: Mutex<()> = Mutex::new(());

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
    fn folded_fts_writer_upgrade_preserves_versions_and_rollback() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("folded-fts-writer");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        let note = source.join("report.md");
        fs::write(&note, "# Report\nUnique witness text.\n").unwrap();
        let root = root(source);
        let directory = work.join("catalog");
        let cancel = Cancellation::default();
        let mut index = Store::at(&directory).unwrap();
        index.enable(&root).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let trigger = |db: &Connection| -> String {
            db.query_row(
                "SELECT sql FROM sqlite_schema WHERE name='docs_update'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(trigger(&index.0).contains("WHEN new.id <> old.id OR new.folded <> old.folded"));
        index.0.execute_batch("DROP TRIGGER docs_update;").unwrap();
        index.0.execute_batch(LEGACY_CONTENT_TERMS_UPDATE).unwrap();
        let before = index.scope_at(&root.path).unwrap().unwrap();
        let hit = index
            .research_hit_at(&before, Path::new("report.md"))
            .unwrap()
            .unwrap();
        let old_version = hit.version_key();
        drop(index);
        let mut index = Store::open_existing(&directory).unwrap().unwrap();
        assert_eq!(trigger(&index.0), LEGACY_CONTENT_TERMS_UPDATE);
        // A same-content replacement changes file identity/version; it must
        // never retain an old source witness just because postings are equal.
        let replacement = root.path.join("replacement");
        fs::write(&replacement, "# Report\nUnique witness text.\n").unwrap();
        fs::rename(&replacement, &note).unwrap();
        let failure = index.rebuild_research(&root, &cancel, || Err("test rollback".into()));
        assert!(failure.is_err());
        assert_eq!(trigger(&index.0), LEGACY_CONTENT_TERMS_UPDATE);
        assert_eq!(
            index
                .research_hit_at(&before, Path::new("report.md"))
                .unwrap()
                .unwrap()
                .version_key(),
            old_version
        );
        let scan = index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        assert_eq!(scan.reused, 0);
        assert!(trigger(&index.0).contains("WHEN new.id <> old.id OR new.folded <> old.folded"));
        assert!(!index.scope_current(&before).unwrap());
        let after = index.scope_at(&root.path).unwrap().unwrap();
        let hits = index
            .search_research_scope_page(&after, "unique witness", None, 10)
            .unwrap()
            .unwrap();
        assert_eq!(hits.hits.len(), 1);
        assert_ne!(hits.hits[0].version_key(), old_version);
        assert!(index.confirm(&hits.hits[0], &cancel).is_ok());
        index
            .0
            .execute_batch(
                "INSERT INTO content_terms(content_terms,rank) VALUES('integrity-check',1);",
            )
            .unwrap();
        fs::write(&note, "# Report\nDifferent marker.\n").unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let after = index.scope_at(&root.path).unwrap().unwrap();
        assert!(
            index
                .search_research_scope_page(&after, "unique witness", None, 10)
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            index
                .search_research_scope_page(&after, "different marker", None, 10)
                .unwrap()
                .unwrap()
                .hits
                .len(),
            1
        );
        fs::remove_file(&note).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let after = index.scope_at(&root.path).unwrap().unwrap();
        assert!(
            index
                .search_research_scope_page(&after, "different marker", None, 10)
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );
        index
            .0
            .execute_batch(
                "INSERT INTO content_terms(content_terms,rank) VALUES('integrity-check',1);",
            )
            .unwrap();
        drop(index);
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn folded_fts_legacy_incremental_and_ordinary_writers_upgrade() {
        use jwm_file_core::IndexChildKey;
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("folded-fts-writers");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        let note = source.join("report.md");
        let body = "Stable 中文 witness.";
        fs::write(&note, body).unwrap();
        let root = root(source);
        let cancel = Cancellation::default();
        let legacy = |store: &Store| {
            store.0.execute_batch("DROP TRIGGER docs_update;").unwrap();
            store.0.execute_batch(LEGACY_CONTENT_TERMS_UPDATE).unwrap();
        };
        let trigger = |store: &Store| -> String {
            store
                .0
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name='docs_update'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let mut index = Store::at(&work.join("research")).unwrap();
        index.enable(&root).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        legacy(&index);
        let previous = index.scope_at(&root.path).unwrap().unwrap();
        let old = index
            .research_hit_at(&previous, Path::new("report.md"))
            .unwrap()
            .unwrap();
        let replacement = root.path.join("replacement");
        fs::write(&replacement, body).unwrap();
        fs::rename(&replacement, &note).unwrap();
        let key = IndexChildKey {
            directory: PathBuf::new(),
            directory_identity: root.identity,
            name: "report.md".into(),
        };
        assert_eq!(
            index
                .enqueue_research_files(&root, &[key], &cancel)
                .unwrap(),
            1
        );
        assert_eq!(
            index.checkpoint_research_files(&root, &cancel).unwrap(),
            ResearchWork::Advanced
        );
        assert!(
            index
                .publish_research_files(&root, &cancel, || Err("test refusal".into()))
                .is_err()
        );
        assert_eq!(trigger(&index), LEGACY_CONTENT_TERMS_UPDATE);
        assert!(index.research_pending(&root).unwrap());
        assert_eq!(
            index
                .publish_research_files(&root, &cancel, || Ok(()))
                .unwrap(),
            ResearchWork::Advanced
        );
        assert!(trigger(&index).contains("WHEN new.id <> old.id OR new.folded <> old.folded"));
        let current = index.scope_at(&root.path).unwrap().unwrap();
        let hit = index
            .research_hit_at(&current, Path::new("report.md"))
            .unwrap()
            .unwrap();
        assert_ne!(hit.version_key(), old.version_key());
        assert!(index.confirm(&old, &cancel).is_err());
        assert!(index.confirm(&hit, &cancel).is_ok());
        index
            .0
            .execute_batch(
                "INSERT INTO content_terms(content_terms,rank) VALUES('integrity-check',1);",
            )
            .unwrap();

        let mut ordinary = Store::at(&work.join("ordinary")).unwrap();
        ordinary.enable(&root).unwrap();
        ordinary.rebuild_text(&root, &cancel, || Ok(())).unwrap();
        legacy(&ordinary);
        fs::write(&replacement, body).unwrap();
        fs::rename(&replacement, &note).unwrap();
        assert!(
            ordinary
                .rebuild_text(&root, &cancel, || Err("test refusal".into()))
                .is_err()
        );
        assert_eq!(trigger(&ordinary), LEGACY_CONTENT_TERMS_UPDATE);
        ordinary.rebuild_text(&root, &cancel, || Ok(())).unwrap();
        assert!(trigger(&ordinary).contains("WHEN new.id <> old.id OR new.folded <> old.folded"));
        ordinary
            .0
            .execute_batch(
                "INSERT INTO content_terms(content_terms,rank) VALUES('integrity-check',1);",
            )
            .unwrap();
        assert_eq!(
            ordinary
                .search("stable", Some(Kind::Note))
                .unwrap()
                .hits
                .len(),
            1
        );
        drop((index, ordinary));
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    #[ignore = "paired catalog publication measurements"]
    fn compare_folded_fts_publication() {
        use std::time::Instant;
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("folded-fts-benchmark");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        let count = 1024;
        let body = "Stable searchable witness alpha beta gamma, 中文内容.\n".repeat(64);
        let content = |i: usize, round: usize, mixed: bool| {
            format!(
                "# Document {i}\n{body}{}\n",
                if mixed && i.is_multiple_of(10) {
                    format!("changed marker {round}")
                } else {
                    String::new()
                }
            )
        };
        for i in 0..count {
            fs::write(source.join(format!("{i:05}.md")), content(i, 0, false)).unwrap();
        }
        let root = root(source);
        let cancel = Cancellation::default();
        let mut stores = [
            Store::at(&work.join("baseline")).unwrap(),
            Store::at(&work.join("candidate")).unwrap(),
        ];
        for store in &mut stores {
            store.enable(&root).unwrap();
            assert_eq!(
                store
                    .rebuild_research(&root, &cancel, || Ok(()))
                    .unwrap()
                    .indexed,
                count
            );
        }
        // Use the exact old trigger body, with a whitespace-only distinction
        // so the real writer's migration recognizes it as an unknown schema
        // and leaves it unchanged in this private baseline catalog.
        let aa = std::env::var_os("JWM_CONTENT_FTS_AA").is_some();
        let baseline_trigger =
            LEGACY_CONTENT_TERMS_UPDATE.replace("ON docs BEGIN", "ON docs  BEGIN");
        for store in stores.iter_mut().take(if aa { 2 } else { 1 }) {
            store.0.execute_batch("DROP TRIGGER docs_update;").unwrap();
            store.0.execute_batch(&baseline_trigger).unwrap();
        }
        println!(
            "mode,round,order,baseline_stage_ms,candidate_stage_ms,baseline_publish_ms,candidate_publish_ms"
        );
        for (mode, mixed, rounds) in [
            ("same", false, 6),
            ("mixed", true, 6),
            ("unchanged", true, 6),
        ] {
            for round in 0..rounds {
                for i in 0..if mode == "unchanged" { 0 } else { count } {
                    fs::write(
                        root.path.join(format!("{i:05}.md")),
                        content(i, round, mixed),
                    )
                    .unwrap();
                }
                let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
                let mut timings = [(0., 0.); 2];
                for i in order {
                    let store = &mut stores[i];
                    let snapshot = store.scope_at(&root.path).unwrap().unwrap();
                    store.0.pragma_update(None, "temp_store", "FILE").unwrap();
                    store
                        .0
                        .pragma_update(Some("temp"), "cache_size", -16 * 1024)
                        .unwrap();
                    limit_database(&store.0, "temp", MAX_RESEARCH_STAGE_BYTES).unwrap();
                    store
                        .0
                        .execute_batch(include_str!("research-stage.sql"))
                        .unwrap();
                    let began = Instant::now();
                    let (s, bytes) = store.stage_research(&snapshot, &cancel).unwrap();
                    let stage_ms = began.elapsed().as_secs_f64() * 1e3;
                    assert_eq!(s.indexed, count);
                    assert_eq!(s.reused, if mode == "unchanged" { count } else { 0 });
                    let began = Instant::now();
                    store
                        .publish_research(&snapshot, (s.indexed, bytes), &cancel, || Ok(()))
                        .unwrap();
                    timings[i] = (stage_ms, began.elapsed().as_secs_f64() * 1e3);
                    store.0.execute_batch("INSERT INTO content_terms(content_terms,rank) VALUES('integrity-check',1); INSERT INTO question_en(question_en,rank) VALUES('integrity-check',1);").unwrap();
                }
                let trigger = |store: &Store| -> String {
                    store
                        .0
                        .query_row(
                            "SELECT sql FROM sqlite_schema WHERE name='docs_update'",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap()
                };
                assert_eq!(trigger(&stores[0]), baseline_trigger);
                if aa {
                    assert_eq!(trigger(&stores[1]), baseline_trigger);
                } else {
                    assert!(
                        trigger(&stores[1])
                            .contains("WHEN new.id <> old.id OR new.folded <> old.folded")
                    );
                }
                type Record = (i64, Vec<u8>, Vec<u8>, String, String, String);
                let records = |store: &Store| -> Vec<Record> {
                    store.0.prepare("SELECT id,relative,version,title,detail,folded FROM docs ORDER BY relative").unwrap()
                        .query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
                };
                assert_eq!(records(&stores[0]), records(&stores[1]));
                for q in [
                    "stable searchable",
                    "changed marker",
                    "中文内容",
                    "nonexistent",
                ] {
                    let query = |store: &Store| -> Vec<i64> {
                        store.0.prepare("SELECT rowid FROM content_terms WHERE content_terms MATCH ? ORDER BY rowid").unwrap()
                            .query_map([q], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
                    };
                    assert_eq!(query(&stores[0]), query(&stores[1]));
                }
                println!(
                    "{mode},{round},{},{:.3},{:.3},{:.3},{:.3}",
                    if order[0] == 0 { "AB" } else { "BA" },
                    timings[0].0,
                    timings[1].0,
                    timings[0].1,
                    timings[1].1
                );
            }
        }
        drop(stores);
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn first_research_scan_rejects_excessive_depth_before_staging() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("over-depth");
        let source = work.join("source");
        let deep: PathBuf = std::iter::repeat_n("d", RESEARCH_WALK_OPTIONS.depth + 1).collect();
        fs::create_dir_all(source.join(&deep)).unwrap();
        fs::write(source.join("report.md"), "A searchable report").unwrap();
        let root = root(source);
        let mut index = Store::at(&work.join("catalog")).unwrap();
        index.enable(&root).unwrap();
        let cancel = Cancellation::default();
        let error = index
            .rebuild_research(&root, &cancel, || panic!("must not publish"))
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ResearchLimit>(),
            Some(ResearchLimit::Traversal)
        ));
        assert!(!index.indexed(&root).unwrap());
        fs::remove_dir(root.path.join(&deep)).unwrap();
        let scan = index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        assert_eq!(scan.indexed, 1);
        drop(index);
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn full_porter_upgrade_preserves_legacy_reads_and_retries_after_reclamation() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("porter-full");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("report.md"),
            format!(
                "# Retained\n{}",
                "Repeatable source witness.\n".repeat(8_000)
            ),
        )
        .unwrap();
        let root = root(source);
        let directory = work.join("catalog");
        let mut index = Store::at(&directory).unwrap();
        let cancel = Cancellation::default();
        index.enable(&root).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        index
            .0
            .execute_batch(
                "DROP TRIGGER docs_question_en_insert;
            DROP TRIGGER docs_question_en_delete; DROP TRIGGER docs_question_en_update;
            DROP TABLE question_en; PRAGMA user_version=2; VACUUM;",
            )
            .unwrap();
        let size = index
            .0
            .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))
            .unwrap();
        let pages = index
            .0
            .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
            .unwrap();
        let budget = size * pages;
        let scope = index.scope_at(&root.path).unwrap();
        initialize_schema(&mut index.0, budget).unwrap();
        assert!(!index.english_question_available().unwrap());
        assert_eq!(index.scope_at(&root.path).unwrap(), scope);
        assert_eq!(index.search("repeatable", None).unwrap().hits.len(), 1);
        assert_eq!(
            index
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_REVISION
        );
        assert!(!retry_english_question_index(&mut index.0, budget, &cancel).unwrap());
        drop(index);
        // A read open with ample new connection limits still honors the
        // persistent fallback decision instead of repeating the migration.
        let mut index = Store::open_existing(&directory).unwrap().unwrap();
        assert!(!index.english_question_available().unwrap());
        assert_eq!(index.search("repeatable", None).unwrap().hits.len(), 1);
        limit_database(&index.0, "main", budget).unwrap();
        index
            .0
            .execute_batch("DELETE FROM docs; UPDATE roots SET generation=generation+1;")
            .unwrap();
        assert!(retry_english_question_index(&mut index.0, budget, &cancel).unwrap());
        assert!(index.english_question_available().unwrap());
        assert!(
            index
                .0
                .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))
                .unwrap()
                <= pages
        );
        drop(index);
        fs::remove_dir_all(work).unwrap();

        let mut fresh = Connection::open_in_memory().unwrap();
        let error = initialize_schema(&mut fresh, 4096).unwrap_err();
        assert!(sqlite_full(error.as_ref()));
        assert_eq!(
            fresh
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            0,
            "an incomplete new profile cannot claim the legacy fallback"
        );
    }

    #[test]
    fn porter_migration_indexes_published_bytes_without_reextracting_sources() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("porter-migration");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        let path = source.join("report.md");
        fs::write(
            &path,
            "# Mechanics\nThe oscillations of wings were studied.\n",
        )
        .unwrap();
        let root = root(source);
        let directory = work.join("catalog");
        let mut index = Store::at(&directory).unwrap();
        let cancel = Cancellation::default();
        index.enable(&root).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let scope = index.scope_at(&root.path).unwrap().unwrap();
        let source_version = fs::metadata(&path).unwrap();
        index
            .0
            .execute_batch("DROP TABLE question_en; PRAGMA user_version = 2;")
            .unwrap();
        drop(index);
        let mut index = Store::open_existing(&directory).unwrap().unwrap();
        assert_eq!(index.scope_at(&root.path).unwrap().unwrap(), scope);
        assert_eq!(
            fs::metadata(&path).unwrap().ctime_nsec(),
            source_version.ctime_nsec()
        );
        let search = |index: &Store, scope: &Scope, terms: &[String]| {
            index
                .search_research_question_page(
                    scope,
                    QuestionRequest {
                        terms,
                        tokenizer: QuestionTokenizer::EnglishPorter,
                        kind: None,
                        tags: &[],
                        include_non_markdown: true,
                        ranking: None,
                        required_phrases: &[],
                        after: None,
                        limit: 10,
                        cancel: &cancel,
                    },
                )
                .unwrap()
                .unwrap()
        };
        let hits = search(&index, &scope, &["oscillating".into(), "study".into()]);
        assert_eq!(hits.hits.len(), 1);
        assert!(hits.hits[0].ranked.fields.contains(MatchField::Body));
        fs::write(&path, "# Updated\nThe quiet chamber is empty.\n").unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let current = index.scope_at(&root.path).unwrap().unwrap();
        assert!(
            search(&index, &current, &["oscillating".into(), "study".into()])
                .hits
                .is_empty()
        );
        assert_eq!(search(&index, &current, &["quiet".into()]).hits.len(), 1);
        fs::remove_file(&path).unwrap();
        index.rebuild_research(&root, &cancel, || Ok(())).unwrap();
        let current = index.scope_at(&root.path).unwrap().unwrap();
        assert!(search(&index, &current, &["quiet".into()]).hits.is_empty());
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn legacy_catalog_open_restores_schema_without_rebuilding_content() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
        let work = owned("schema-upgrade");
        let source = work.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("report.md"),
            "# Existing review\nrepeatable source witness\n",
        )
        .unwrap();
        let root = root(source);
        let directory = work.join("catalog");
        let mut index = Store::at(&directory).unwrap();
        index.enable(&root).unwrap();
        index
            .rebuild_research(&root, &Cancellation::default(), || Ok(()))
            .unwrap();
        let scope = index.scope_at(&root.path).unwrap();
        index
            .0
            .execute_batch("DROP TABLE research_ready_names; PRAGMA user_version = 0;")
            .unwrap();
        drop(index);

        let index = Store::open_existing(&directory).unwrap().unwrap();
        assert_eq!(index.scope_at(&root.path).unwrap(), scope);
        assert_eq!(index.search("source witness", None).unwrap().hits.len(), 1);
        assert_eq!(
            index
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_REVISION
        );
        index
            .0
            .prepare("SELECT * FROM research_ready_names")
            .unwrap();
        fs::remove_dir_all(work).unwrap();
    }

    #[test]
    fn explicit_roots_incremental_text_fts_revocation_and_identity_checks() {
        let _worker = INDEX_FIXTURE.lock().unwrap();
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
        let _worker = INDEX_FIXTURE.lock().unwrap();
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
