//! Optional local hybrid retrieval for version-checked research catalogs.

mod cache;
mod facets;
mod ollama;
mod pdf_columns;
mod pdf_rerank;
mod pdf_tables;
mod pdf_text;
#[cfg(test)]
mod rebuild_tests;
mod scope_witness;

use super::{
    Catalog, Kind, PdfCoverage, RootGeneration, RootState, TextHit, TextIndex, TextIndexError,
    TextPageRequest, TextSearchPage, check_active,
};
use crate::store::{Root, SpaceId, Store};
use cache::{Candidate, DocumentKey, Publication};
use facets::Facets;
use jwm_content_index::{
    QuestionTokenizer, ResearchRank, SEARCH_RESULT_LIMIT, english_question_evidence_batch,
};
use jwm_file_core::Cancellation;
use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet, VecDeque},
    ffi::OsStr,
    fmt, io,
    ops::Range,
    os::unix::ffi::OsStrExt,
    os::unix::fs::FileExt,
    path::Path,
    time::UNIX_EPOCH,
};

pub use ollama::{LocalOllama, OLLAMA_MODEL, OLLAMA_MODEL_DIGEST};
pub(crate) use pdf_rerank::RerankCandidate;

const MAX_DOCUMENTS: usize = 50_000;
const MAX_CHUNKS: usize = 128_000;
const MAX_CANDIDATES: usize = SEARCH_RESULT_LIMIT * 2;
const CHUNK_BYTES: usize = 1200;
const TABLE_WITNESS_BYTES: usize = 24 * 1024;
const OVERLAP_BYTES: usize = 192;
const MAX_DOCUMENT_CHUNKS: usize = 64;
const SEMANTIC_PREFIX_BYTES: usize = 64 * 1024;
const EMBEDDING_BATCH: usize = 16;
// Changes to source selection or passage offsets invalidate both publication
// reads and reuse of vectors from a previous build.
const SOURCE_PLAN_REVISION: u8 = 6;

#[derive(Clone, Copy)]
struct RebuildCapacity {
    documents: usize,
    chunks: usize,
}

struct QueuedPassage {
    root: usize,
    hit: TextHit,
    page: u32,
    range: Range<usize>,
    text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EmbeddingModel {
    name: String,
    revision: String,
    dimensions: usize,
}

impl EmbeddingModel {
    /// `revision` must change if weights, preprocessing, or vector output changes.
    pub fn new(
        name: impl Into<String>,
        revision: impl Into<String>,
        dimensions: usize,
    ) -> Option<Self> {
        let name = name.into();
        let revision = revision.into();
        (!name.is_empty()
            && !revision.is_empty()
            && revision.len() <= 256
            && (1..=1024).contains(&dimensions))
        .then_some(Self {
            name,
            revision,
            dimensions,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    fn key(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(self.dimensions.to_le_bytes());
        hash.update(self.revision.as_bytes());
        hash.finalize().into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EmbeddingInput {
    Passage,
    Query,
}

/// A locally running model that returns vectors in input order. The caller must
/// choose the provider explicitly before any query or passage is given to it.
pub trait EmbeddingProvider {
    fn model(&self) -> EmbeddingModel;

    fn verify(&mut self, cancel: &Cancellation) -> Result<(), EmbeddingError> {
        cancel.check().map_err(|_| EmbeddingError::Cancelled)
    }

    fn embed(
        &mut self,
        kind: EmbeddingInput,
        inputs: &[&str],
        cancel: &Cancellation,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError>;
}

#[derive(Debug)]
pub enum EmbeddingError {
    Cancelled,
    Input(io::Error),
    Unavailable(&'static str),
    InvalidOutput,
}

impl fmt::Display for EmbeddingError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => out.write_str("Embedding was cancelled"),
            Self::Input(error) => error.fmt(out),
            Self::Unavailable(reason) => out.write_str(reason),
            Self::InvalidOutput => out.write_str("The embedding model returned invalid vectors"),
        }
    }
}

impl std::error::Error for EmbeddingError {}

#[derive(Debug)]
pub enum SemanticError {
    Index(TextIndexError),
    State(io::Error),
    Cache(rusqlite::Error),
    Model(EmbeddingError),
    InvalidCache,
}

impl fmt::Display for SemanticError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Index(error) => error.fmt(out),
            Self::State(error) => error.fmt(out),
            Self::Cache(error) => error.fmt(out),
            Self::Model(error) => error.fmt(out),
            Self::InvalidCache => out.write_str("The derived embedding cache is invalid"),
        }
    }
}

impl std::error::Error for SemanticError {}

impl From<TextIndexError> for SemanticError {
    fn from(error: TextIndexError) -> Self {
        Self::Index(error)
    }
}

impl From<io::Error> for SemanticError {
    fn from(error: io::Error) -> Self {
        Self::State(error)
    }
}

impl From<rusqlite::Error> for SemanticError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Cache(error)
    }
}

impl From<EmbeddingError> for SemanticError {
    fn from(error: EmbeddingError) -> Self {
        match error {
            EmbeddingError::Cancelled => Self::Index(TextIndexError::Cancelled),
            error => Self::Model(error),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SemanticCoverage {
    pub model: String,
    pub indexed_roots: usize,
    pub documents: usize,
    pub embedded_documents: usize,
    pub chunks: usize,
    /// At least one root, document, page, or tail fell outside the embedding budget.
    pub partial: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SemanticStatus {
    Disabled,
    FilteredLexical,
    NeedsIndex,
    Ready(SemanticCoverage),
    /// The lexical catalog advanced. This search verified any reused passages
    /// against its current source versions and authorization.
    Retained {
        model: String,
    },
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SemanticPart {
    Text {
        byte_range: Range<usize>,
    },
    Pdf {
        page: u32,
        byte_range: Range<usize>,
    },
    /// UTF-8 range in a physically verified reading column on this PDF page.
    PdfColumn {
        page: u32,
        column: u32,
        byte_range: Range<usize>,
    },
    /// UTF-8 range in a visible table's row-ordered text, distinct from page text.
    PdfTable {
        page: u32,
        table: u32,
        byte_range: Range<usize>,
    },
}

impl SemanticPart {
    pub fn page(&self) -> Option<u32> {
        match self {
            Self::Text { .. } => None,
            Self::Pdf { page, .. } | Self::PdfColumn { page, .. } | Self::PdfTable { page, .. } => {
                Some(*page)
            }
        }
    }

    pub fn byte_range(&self) -> Range<usize> {
        match self {
            Self::Text { byte_range }
            | Self::Pdf { byte_range, .. }
            | Self::PdfColumn { byte_range, .. }
            | Self::PdfTable { byte_range, .. } => byte_range.clone(),
        }
    }

    pub fn table_index(&self) -> Option<u32> {
        match self {
            Self::PdfTable { table, .. } => Some(*table),
            _ => None,
        }
    }

    pub fn column_index(&self) -> Option<u32> {
        match self {
            Self::PdfColumn { column, .. } => Some(*column),
            _ => None,
        }
    }
}

/// A retrieval location in an exact, confirmed indexed source revision.
#[derive(Clone, Debug)]
pub struct SemanticEvidence {
    hit: TextHit,
    part: SemanticPart,
}

pub(crate) struct AnswerPassage {
    pub location: EvidenceLocator,
    pub text: String,
    pub matched_terms: usize,
}

pub(crate) struct AnswerPassages {
    pub primary: AnswerPassage,
    pub supplements: Vec<AnswerPassage>,
    pub reserve: Vec<AnswerPassage>,
    pub ordered: Vec<AnswerPassage>,
    pub comparisons: Vec<ComparisonEvidence>,
    pub training: Option<TrainingEvidence>,
    pub facts: Vec<FactEvidence>,
    pub fact_unavailable: bool,
    pub completions: Vec<PassageCompletion>,
}

pub(crate) struct FactEvidence {
    pub passage: AnswerPassage,
    pub task_binding: Option<(String, String)>,
}

pub(crate) struct TrainingEvidence {
    pub required: [AnswerPassage; 2],
    pub components: Option<AnswerPassage>,
}

pub(crate) struct ComparisonEvidence {
    pub binding: Option<AnswerPassage>,
    pub results: AnswerPassage,
    pub pair: [String; 2],
}

pub(crate) struct PassageCompletion {
    pub original: EvidenceLocator,
    pub updated: EvidenceLocator,
    pub text: String,
}

pub(crate) struct LocatedPdfTable {
    pub view: jwm_pdf::TableText,
    pub caption: Option<(EvidenceLocator, String)>,
}

pub(crate) enum CategoryLookup {
    Absent,
    Excluded,
    Unresolved,
    Found {
        table: jwm_pdf::CategoryTable,
        passages: Vec<AnswerPassage>,
        pages: Vec<u32>,
    },
}

pub(crate) struct NamedPdfTable {
    pub location: EvidenceLocator,
    pub table: LocatedPdfTable,
}

pub(crate) struct MultipartPdfTable {
    pub parts: Vec<NamedPdfTable>,
    pub declarations: Vec<(EvidenceLocator, String)>,
}

/// A durable local citation locator. Raw paths never go to an embedding or
/// generation provider. Reopening requires the original authorized scope.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceLocator {
    version: u8,
    space: [u8; 8],
    authorization: i64,
    root_path: Vec<u8>,
    root_identity: Vec<u8>,
    relative: Vec<u8>,
    revision: Vec<u8>,
    part: SemanticPart,
}

impl EvidenceLocator {
    fn new(
        space: SpaceId,
        authorization: i64,
        hit: &TextHit,
        part: SemanticPart,
    ) -> Result<Self, TextIndexError> {
        let root = hit.root();
        let locator = Self {
            version: 1,
            space: space.cache_key(),
            authorization,
            root_path: root.path.as_os_str().as_bytes().to_vec(),
            root_identity: root.identity.clone(),
            relative: hit.relative_path().as_os_str().as_bytes().to_vec(),
            revision: hit.hit.version_key().to_vec(),
            part,
        };
        if !locator.is_valid() {
            return Err(TextIndexError::HitExpired);
        }
        Ok(locator)
    }

    pub fn root_path(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.root_path))
    }

    pub fn relative_path(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.relative))
    }

    pub fn part(&self) -> &SemanticPart {
        &self.part
    }

    pub fn version_key(&self) -> &[u8] {
        &self.revision
    }

    fn is_valid(&self) -> bool {
        let range = self.part.byte_range();
        let max_bytes = match self.part {
            SemanticPart::PdfTable { .. } => TABLE_WITNESS_BYTES,
            SemanticPart::Pdf { .. } | SemanticPart::PdfColumn { .. } => {
                CHUNK_BYTES + pdf_text::CUT_SENTENCE_BYTES
            }
            SemanticPart::Text { .. } => CHUNK_BYTES,
        };
        self.version == 1
            && self.revision.len() == 56
            && self.part.page() != Some(0)
            && self
                .part
                .column_index()
                .is_none_or(|column| (1..=2).contains(&column))
            && range.end <= super::TEXT_BODY_INDEX_BYTES
            && range
                .end
                .checked_sub(range.start)
                .is_some_and(|len| (1..=max_bytes).contains(&len))
            && !self.relative.is_empty()
            && self
                .relative
                .split(|byte| *byte == b'/')
                .all(|part| !matches!(part, b"" | b"." | b"..") && !part.contains(&0))
    }
}

impl SemanticEvidence {
    pub fn hit(&self) -> &TextHit {
        &self.hit
    }

    pub fn part(&self) -> &SemanticPart {
        &self.part
    }
}

pub struct HybridRequest<'a, 'provider> {
    pub query: &'a str,
    pub roots: &'a [Root],
    pub limit: usize,
    pub provider: Option<&'provider mut dyn EmbeddingProvider>,
}

#[derive(Debug)]
pub struct HybridSearch {
    pub page: TextSearchPage,
    pub status: SemanticStatus,
    pub evidence: Vec<SemanticEvidence>,
}

/// Uses a private derived cache alongside the lexical catalogs. The base mode
/// does not inspect the cache or connect to a model service.
pub struct SemanticIndex<'a>(&'a TextIndex);

impl<'a> SemanticIndex<'a> {
    pub fn new(index: &'a TextIndex) -> Self {
        Self(index)
    }

    /// Build a replaceable snapshot in the worker. An interrupted or stale
    /// build rolls back before readers can see any of its partial writes.
    pub fn rebuild(
        &self,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        provider: &mut dyn EmbeddingProvider,
        cancel: &Cancellation,
    ) -> Result<SemanticCoverage, SemanticError> {
        self.rebuild_with_capacity(
            store,
            space,
            roots,
            provider,
            cancel,
            RebuildCapacity {
                documents: MAX_DOCUMENTS,
                chunks: MAX_CHUNKS,
            },
        )
    }

    fn rebuild_with_capacity(
        &self,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        provider: &mut dyn EmbeddingProvider,
        cancel: &Cancellation,
        capacity: RebuildCapacity,
    ) -> Result<SemanticCoverage, SemanticError> {
        let snapshot = Snapshot::observe(self.0, store, space, roots, cancel)?;
        let indexed_roots = snapshot
            .generations
            .iter()
            .filter(|root| root.state == RootState::Indexed)
            .count();
        if indexed_roots == 0 {
            return Err(TextIndexError::NotIndexed.into());
        }
        provider.verify(cancel)?;
        let model = provider.model();
        let mut db = cache::open(&self.0.0, space, true)?.ok_or(SemanticError::InvalidCache)?;
        let transaction = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut publication = Publication {
            revision: snapshot.key(),
            topology: snapshot.topology(),
            model: model.key(),
            coverage: SemanticCoverage {
                model: model.name().to_owned(),
                indexed_roots,
                partial: indexed_roots != roots.len(),
                ..SemanticCoverage::default()
            },
        };
        let previous = Publication::read(&transaction)?;
        let reuse = previous.as_ref().is_some_and(|previous| {
            previous.model == publication.model && previous.topology == publication.topology
        });
        let complete = previous.is_some_and(|previous| !previous.coverage.partial);
        let mut copy_passage = transaction.prepare(
            "INSERT INTO next_chunks SELECT * FROM chunks
             WHERE root=? AND relative=? AND version=? AND page=? AND start=? AND end=?",
        )?;
        let mut copy_pdf_witness = transaction.prepare(
            "INSERT INTO next_pdf_witnesses SELECT * FROM pdf_witnesses
             WHERE root=? AND relative=? AND version=? AND page=? AND start=? AND end=? AND digest=?",
        )?;
        let mut insert_chunk =
            transaction.prepare("INSERT INTO next_chunks VALUES (?,?,?,?,?,?,?)")?;
        let mut insert_pdf_witness =
            transaction.prepare("INSERT INTO next_pdf_witnesses VALUES (?,?,?,?,?,?,?)")?;
        let mut pending = Vec::<QueuedPassage>::with_capacity(EMBEDDING_BATCH);
        let mut flush = |pending: &mut Vec<QueuedPassage>| -> Result<(), SemanticError> {
            if pending.is_empty() {
                return Ok(());
            }
            let (revision, current_roots) = store
                .root_authorization(space)
                .map_err(TextIndexError::from)?;
            if revision != snapshot.authorization || current_roots != roots {
                return Err(TextIndexError::RootNotAuthorized.into());
            }
            let mut previous = None;
            for passage in pending.iter() {
                let key = (passage.root, passage.hit.relative_path());
                if previous != Some(key) {
                    // Sources can change while other short documents fill this
                    // batch. Reconfirm each distinct source before inference.
                    self.0.confirm(store, space, &passage.hit, cancel)?;
                    previous = Some(key);
                }
            }
            let inputs: Vec<_> = pending
                .iter()
                .map(|passage| passage.text.as_str())
                .collect();
            let vectors = encode(provider, &model, EmbeddingInput::Passage, &inputs, cancel)?;
            for (passage, vector) in pending.iter().zip(vectors) {
                let bytes: Vec<_> = vector.into_iter().flat_map(f32::to_le_bytes).collect();
                insert_chunk.execute(params![
                    passage.root as i64,
                    passage.hit.relative_path().as_os_str().as_bytes(),
                    passage.hit.hit.version_key(),
                    passage.page,
                    passage.range.start as i64,
                    passage.range.end as i64,
                    bytes
                ])?;
                if passage.page != 0 {
                    let digest: [u8; 32] = Sha256::digest(passage.text.as_bytes()).into();
                    insert_pdf_witness.execute(params![
                        passage.root as i64,
                        passage.hit.relative_path().as_os_str().as_bytes(),
                        passage.hit.hit.version_key(),
                        passage.page,
                        passage.range.start as i64,
                        passage.range.end as i64,
                        digest,
                    ])?;
                }
            }
            pending.clear();
            Ok(())
        };
        let mut queue = |ordinal: usize, hit: &TextHit, passages: Vec<Passage<'_>>| {
            let relative = hit.relative_path().as_os_str().as_bytes();
            let version = hit.hit.version_key();
            for passage in passages {
                check_active(cancel)?;
                if reuse {
                    if hit.kind() == Kind::Pdf && passage.page != 0 {
                        let digest: [u8; 32] = Sha256::digest(passage.text.as_bytes()).into();
                        if copy_pdf_witness.execute(params![
                            ordinal as i64,
                            relative,
                            version,
                            passage.page,
                            passage.range.start as i64,
                            passage.range.end as i64,
                            digest,
                        ])? != 0
                        {
                            if copy_passage.execute(params![
                                ordinal as i64,
                                relative,
                                version,
                                passage.page,
                                passage.range.start as i64,
                                passage.range.end as i64,
                            ])? != 0
                            {
                                continue;
                            }
                            transaction.execute(
                                "DELETE FROM next_pdf_witnesses
                                 WHERE root=? AND relative=? AND page=? AND start=?",
                                params![
                                    ordinal as i64,
                                    relative,
                                    passage.page,
                                    passage.range.start as i64
                                ],
                            )?;
                        }
                    } else if hit.kind() != Kind::Pdf
                        && copy_passage.execute(params![
                            ordinal as i64,
                            relative,
                            version,
                            passage.page,
                            passage.range.start as i64,
                            passage.range.end as i64,
                        ])? != 0
                    {
                        continue;
                    }
                }
                pending.push(QueuedPassage {
                    root: ordinal,
                    hit: hit.clone(),
                    page: passage.page,
                    range: passage.range,
                    text: passage.text.to_owned(),
                });
                if pending.len() == EMBEDDING_BATCH {
                    flush(&mut pending)?;
                }
            }
            Ok::<(), SemanticError>(())
        };
        let mut cursor = None;
        let mut priority = VecDeque::new();
        let mut deferred = VecDeque::new();
        let mut deeper_sources = Vec::new();
        let mut scanned = false;
        loop {
            let hit = if let Some(hit) = priority.pop_front() {
                hit
            } else if scanned {
                let Some(hit) = deferred.pop_front() else {
                    break;
                };
                hit
            } else {
                let page = self.0.search_page_expected_roots(
                    store,
                    space,
                    roots,
                    TextPageRequest {
                        query: "",
                        cursor: cursor.as_ref(),
                        limit: SEARCH_RESULT_LIMIT,
                    },
                    cancel,
                )?;
                for hit in page.search.hits {
                    if matches!(hit.kind(), Kind::Note | Kind::Pdf) {
                        priority.push_back(hit);
                    } else if matches!(hit.kind(), Kind::Code | Kind::Log) {
                        if deferred.len() < capacity.documents {
                            deferred.push_back(hit);
                        } else {
                            publication.coverage.partial = true;
                        }
                    }
                }
                cursor = page.next_cursor;
                scanned = cursor.is_none();
                continue;
            };
            check_active(cancel)?;
            if publication.coverage.documents == capacity.documents
                || publication.coverage.chunks == capacity.chunks
            {
                publication.coverage.partial = true;
                break;
            }
            let ordinal = roots
                .iter()
                .position(|root| root == hit.root())
                .ok_or(TextIndexError::CursorExpired)?;
            publication.coverage.documents += 1;
            let source = match self.0.confirm(store, space, &hit, cancel) {
                Ok(source) => source,
                Err(TextIndexError::HitExpired) => {
                    publication.coverage.partial = true;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let relative = hit.relative_path().as_os_str().as_bytes();
            let version = source.version().cache_key_bytes();
            let remaining = capacity.chunks - publication.coverage.chunks;
            let reuse_source = reuse && matches!(hit.kind(), Kind::Note | Kind::Code | Kind::Log);
            if reuse_source
                && complete
                && source.version().byte_len() <= SEMANTIC_PREFIX_BYTES as u64
            {
                let copied = transaction.execute(
                        "INSERT INTO next_chunks SELECT * FROM chunks
                         WHERE root=? AND relative=? AND version=? AND
                         (SELECT count(*) FROM chunks WHERE root=? AND relative=? AND version=?) <= ?",
                        params![ordinal as i64, relative, version, ordinal as i64, relative, version, remaining as i64],
                    )?;
                if copied != 0 {
                    publication.coverage.chunks += copied;
                    publication.coverage.embedded_documents += 1;
                    continue;
                }
            }
            let may_extend = hit.kind() == Kind::Pdf
                || source.version().byte_len() > SEMANTIC_PREFIX_BYTES as u64;
            let (parts, partial) =
                self.source_parts_with_limit(&hit, &source, SEMANTIC_PREFIX_BYTES, cancel)?;
            let mut passages = prefix_passages(&parts);
            let has_deeper = passages.len() > MAX_DOCUMENT_CHUNKS || (may_extend && partial);
            publication.coverage.partial |= partial && !has_deeper;
            passages.truncate(MAX_DOCUMENT_CHUNKS);
            publication.coverage.partial |= passages.len() > remaining;
            passages.truncate(remaining);
            // Include queued chunks in the shared budget before another
            // document is considered. The queue itself holds at most one batch.
            let embedded = !passages.is_empty();
            publication.coverage.chunks += passages.len();
            publication.coverage.embedded_documents += usize::from(embedded);
            queue(ordinal, &hit, passages)?;
            if has_deeper {
                deeper_sources.push((ordinal, hit, embedded));
            }
        }
        // Give every admitted source its opening coverage before using spare
        // vectors for deeper evidence, with a fair share per remaining source.
        let deeper_count = deeper_sources.len();
        for (offset, (ordinal, hit, embedded)) in deeper_sources.into_iter().enumerate() {
            check_active(cancel)?;
            let remaining = capacity.chunks - publication.coverage.chunks;
            if remaining == 0 {
                publication.coverage.partial = true;
                break;
            }
            let source = self.0.confirm(store, space, &hit, cancel)?;
            let (parts, partial) =
                self.source_parts_with_limit(&hit, &source, super::TEXT_BODY_INDEX_BYTES, cancel)?;
            let mut passages = deeper_passages(&parts);
            let limit = MAX_DOCUMENT_CHUNKS.min((remaining / (deeper_count - offset)).max(1));
            publication.coverage.partial |= partial || passages.len() > limit;
            retain_passage_coverage(&mut passages, limit);
            publication.coverage.chunks += passages.len();
            publication.coverage.embedded_documents +=
                usize::from(!embedded && !passages.is_empty());
            queue(ordinal, &hit, passages)?;
        }
        drop(queue);
        flush(&mut pending)?;
        drop(flush);
        drop(copy_passage);
        drop(copy_pdf_witness);
        drop(insert_chunk);
        drop(insert_pdf_witness);
        snapshot.verify(self.0, store, space, roots, cancel)?;
        publication.publish(&transaction)?;
        snapshot.verify(self.0, store, space, roots, cancel)?;
        transaction.commit()?;
        Ok(publication.coverage)
    }

    pub fn search(
        &self,
        store: &Store,
        space: SpaceId,
        request: HybridRequest<'_, '_>,
        cancel: &Cancellation,
    ) -> Result<HybridSearch, TextIndexError> {
        let HybridRequest {
            query,
            roots,
            limit,
            provider,
        } = request;
        let lexical = || {
            self.0.search_page_expected_roots(
                store,
                space,
                roots,
                TextPageRequest {
                    query,
                    cursor: None,
                    limit,
                },
                cancel,
            )
        };
        let fallback = |status| {
            Ok(HybridSearch {
                page: lexical()?,
                status,
                evidence: Vec::new(),
            })
        };
        let Some(provider) = provider.filter(|_| !query.trim().is_empty()) else {
            return fallback(SemanticStatus::Disabled);
        };
        let parsed = super::query::parse(query)?;
        if parsed.has_filters() && parsed.text.trim().is_empty() {
            return fallback(SemanticStatus::FilteredLexical);
        }
        let Some(phrases) = super::query::required_phrases(&parsed.text) else {
            return fallback(SemanticStatus::FilteredLexical);
        };
        if !(1..=SEARCH_RESULT_LIMIT).contains(&limit) {
            return Err(TextIndexError::InvalidPageSize);
        }
        if query.len() > jwm_content_index::SEARCH_QUERY_MAX_BYTES {
            return Err(TextIndexError::QueryTooLong);
        }
        let snapshot = Snapshot::observe(self.0, store, space, roots, cancel)?;
        let context = SearchContext {
            index: self.0,
            store,
            space,
            roots,
            snapshot: &snapshot,
            kind: parsed.kind,
            cancel,
            catalogs: RefCell::new((0..roots.len()).map(|_| None).collect()),
        };
        let mut facets = Facets::new(store, space, &parsed, &phrases, roots.len())?;
        let model = provider.model();
        let ranked = (|| -> Result<_, SemanticError> {
            let Some(mut db) = cache::open(&self.0.0, space, false)? else {
                return Ok(None);
            };
            let read = db.transaction()?;
            let Some(mut publication) = Publication::read(&read)?.filter(|publication| {
                publication.topology == snapshot.topology() && publication.model == model.key()
            }) else {
                return Ok(None);
            };
            let retained = publication.revision != snapshot.key();
            if retained {
                if !snapshot
                    .generations
                    .iter()
                    .any(|root| root.state == RootState::Indexed)
                {
                    return Ok(None);
                }
                facets.get_or_insert_with(|| Facets::unfiltered(roots.len()));
            }
            let candidates = if publication.coverage.chunks == 0 {
                Vec::new()
            } else {
                let mut query_vectors = encode(
                    provider,
                    &model,
                    EmbeddingInput::Query,
                    &[&parsed.text],
                    cancel,
                )?;
                let vector = query_vectors.pop().ok_or(EmbeddingError::InvalidOutput)?;
                cache::nearest(&read, &vector, parsed.kind, retained, cancel, |candidate| {
                    if retained {
                        return context.can_retain(candidate, &mut facets);
                    }
                    if let Some(facets) = &mut facets {
                        Ok(facets
                            .hit_at(&context, &candidate.key)?
                            .is_some_and(|hit| hit.hit.version_key() == candidate.version))
                    } else {
                        Ok(true)
                    }
                })?
            };
            if retained && candidates.is_empty() {
                return Ok(None);
            }
            publication.coverage.model = model.name().to_owned();
            Ok(Some((publication.coverage, candidates, retained)))
        })();
        let (coverage, candidates, retained) = match ranked {
            Ok(Some(result)) => result,
            Ok(None) => return fallback(SemanticStatus::NeedsIndex),
            Err(SemanticError::Index(error)) => return Err(error),
            Err(_) => return fallback(SemanticStatus::Unavailable),
        };
        let mut page = self.0.search_page_expected_roots(
            store,
            space,
            roots,
            TextPageRequest {
                query,
                cursor: None,
                limit: SEARCH_RESULT_LIMIT,
            },
            cancel,
        )?;
        let (hits, evidence) = context.fuse(
            &parsed.text,
            std::mem::take(&mut page.search.hits),
            candidates,
            limit,
            &mut facets,
        )?;
        page.search.hits = hits;
        page.search.has_more = false;
        page.next_cursor = None;
        snapshot.verify(self.0, store, space, roots, cancel)?;
        if let Some(facets) = facets {
            facets.verify(store, space)?;
        }
        Ok(HybridSearch {
            page,
            status: if retained {
                SemanticStatus::Retained {
                    model: coverage.model,
                }
            } else {
                SemanticStatus::Ready(coverage)
            },
            evidence,
        })
    }

    /// Reread a selected retrieval passage against the current, exact source.
    /// PDF byte ranges refer to the recorded text view of the physical page.
    pub fn read_evidence(
        &self,
        store: &Store,
        space: SpaceId,
        evidence: &SemanticEvidence,
        cancel: &Cancellation,
    ) -> Result<String, TextIndexError> {
        let limit = evidence.part.byte_range().end;
        if limit > super::TEXT_BODY_INDEX_BYTES
            || evidence.part.page().is_some() != (evidence.hit.kind() == Kind::Pdf)
        {
            return Err(TextIndexError::HitExpired);
        }
        let source = self.0.confirm(store, space, &evidence.hit, cancel)?;
        let text = if let SemanticPart::PdfTable {
            page,
            table,
            byte_range,
        } = &evidence.part
        {
            pdf_tables::reread(&source, *page, *table, byte_range.clone(), cancel)?
        } else if let SemanticPart::PdfColumn {
            page,
            column,
            byte_range,
        } = &evidence.part
        {
            pdf_columns::reread(&source, *page, *column, byte_range.clone(), cancel)?
        } else if let Some(page) = evidence.part.page() {
            let catalog = self
                .0
                .existing_catalog(evidence.hit.root())?
                .ok_or(TextIndexError::NotIndexed)?;
            read_pdf_range(&catalog, &evidence.hit, page, evidence.part.byte_range())?
                .ok_or(TextIndexError::HitExpired)?
        } else {
            let (parts, _) = self.source_parts_with_limit(&evidence.hit, &source, limit, cancel)?;
            parts
                .first()
                .and_then(|(_, text)| text.get(evidence.part.byte_range()))
                .ok_or(TextIndexError::HitExpired)?
                .to_owned()
        };
        self.0.confirm(store, space, &evidence.hit, cancel)?;
        Ok(text)
    }

    /// Retain the checked source and capture a locator for later citation reads.
    pub fn locate_evidence(
        &self,
        store: &Store,
        space: SpaceId,
        evidence: &SemanticEvidence,
        cancel: &Cancellation,
    ) -> Result<(EvidenceLocator, String), TextIndexError> {
        let (authorization, _) = store.root_authorization(space)?;
        let locator =
            EvidenceLocator::new(space, authorization, &evidence.hit, evidence.part.clone())?;
        let text = self.read_evidence(store, space, evidence, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok((locator, text))
    }

    /// Reopen the exact bytes by saved path, source version and authorized root.
    pub fn read_located_evidence(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<String, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let evidence = SemanticEvidence {
            hit,
            part: locator.part.clone(),
        };
        let text = self.read_evidence(store, space, &evidence, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(text)
    }

    /// Reread the enclosing prose to detect qualifications outside a quote.
    pub(crate) fn read_located_prose_context(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<Option<String>, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let text = match locator.part() {
            SemanticPart::Pdf { page, .. } => {
                let catalog = self
                    .0
                    .existing_catalog(hit.root())?
                    .ok_or(TextIndexError::NotIndexed)?;
                catalog
                    .indexed_pdf_page(&hit.hit, *page)?
                    .map(|page| page.text)
            }
            SemanticPart::Text { .. } => {
                let (parts, partial) = self.source_parts_with_limit(
                    &hit,
                    &source,
                    super::TEXT_BODY_INDEX_BYTES,
                    cancel,
                )?;
                if partial {
                    None
                } else {
                    parts.into_iter().next().map(|(_, text)| text)
                }
            }
            SemanticPart::PdfColumn { .. } | SemanticPart::PdfTable { .. } => None,
        };
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(text)
    }

    pub(crate) fn is_pdf_page_tail(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<bool, TextIndexError> {
        let SemanticPart::Pdf { page, byte_range } = locator.part() else {
            return Ok(false);
        };
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        self.0.confirm(store, space, &hit, cancel)?;
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let matches = catalog
            .indexed_pdf_page(&hit.hit, *page)?
            .is_some_and(|original| {
                original
                    .text
                    .get(byte_range.end..)
                    .is_some_and(|tail| tail.trim().is_empty())
            });
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(matches)
    }

    /// Reopen a native page when its indexed text advertises the requested category.
    /// Layout is proved independently of the ordinary numeric table view.
    pub(crate) fn read_table_category(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        request: (&str, Option<u32>, bool, Option<&str>),
        cancel: &Cancellation,
    ) -> Result<CategoryLookup, TextIndexError> {
        let (category, expected, current, report) = request;
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let pages = catalog.indexed_pdf_pages(&hit.hit)?;
        let mut named_tables = pages
            .iter()
            .filter(|page| jwm_pdf::has_table_category_label(&page.text, category))
            .flat_map(|page| {
                page.text
                    .lines()
                    .filter_map(jwm_pdf::table_caption_number)
                    .filter(|number| expected.is_none_or(|wanted| wanted == *number))
                    .map(move |number| (page, number))
            });
        let Some((candidate, number)) = named_tables.next() else {
            return Ok(CategoryLookup::Absent);
        };
        if named_tables.any(|(_, other)| other != number) || !complete_pdf_text(&hit, pages.len()) {
            return Ok(CategoryLookup::Unresolved);
        }
        if let Some(report) = report
            && let Some(title) = pages.first().and_then(|page| page.text.lines().next())
            && title.trim_end().to_lowercase().ends_with(" report")
            && !pdf_tables::report_matches(title, report)
        {
            return Ok(CategoryLookup::Excluded);
        }
        let prior = |line: &str| {
            let title = line.to_ascii_lowercase();
            [
                "prior reference classifier",
                "prior classifier",
                "previous classifier",
                "earlier classifier",
                "先前分类器",
            ]
            .iter()
            .any(|scope| title.contains(scope))
        };
        if current
            && candidate.text.lines().enumerate().any(|(index, line)| {
                (index <= 1 || jwm_pdf::has_table_caption(line, Some(number))) && prior(line)
            })
        {
            return Ok(CategoryLookup::Excluded);
        }
        let repeated = pages
            .iter()
            .filter(|page| jwm_pdf::has_table_caption(&page.text, Some(number)))
            .count()
            > 1;
        let continued = pages.iter().any(|page| {
            pdf_tables::has_continued_table(&page.text, number)
                || page
                    .text
                    .lines()
                    .any(|line| pdf_tables::has_part_marker(line, number))
        });
        let (table, mut locations, physical_pages) = if repeated || continued {
            let Some(assembly) =
                pdf_tables::read_category_parts(&source, &pages, number, category, report, cancel)?
            else {
                return Ok(CategoryLookup::Unresolved);
            };
            if current
                && pages
                    .iter()
                    .filter(|page| assembly.pages.contains(&page.page))
                    .any(|page| {
                        page.text.lines().enumerate().any(|(index, line)| {
                            (index <= 1 || jwm_pdf::has_table_caption(line, Some(number)))
                                && prior(line)
                        })
                    })
            {
                return Ok(CategoryLookup::Unresolved);
            }
            (assembly.table, assembly.evidence, assembly.pages)
        } else {
            if report.is_some_and(|report| {
                !pages
                    .first()
                    .and_then(|page| page.text.lines().next())
                    .is_some_and(|title| pdf_tables::report_matches(title, report))
            }) {
                return Ok(CategoryLookup::Unresolved);
            }
            let retired = || cancel.check().is_err();
            let document =
                pdf_tables::open(&source, &retired).map_err(pdf_tables::map_pdf_error)?;
            let original = document
                .extract_page(candidate.page, &retired)
                .map_err(pdf_tables::map_pdf_error)?;
            document.verify().map_err(pdf_tables::map_pdf_error)?;
            if original.text != candidate.text {
                return Err(TextIndexError::HitExpired);
            }
            let Some(table) = original.table_category(category, expected) else {
                return Ok(CategoryLookup::Unresolved);
            };
            let locations = table
                .evidence
                .iter()
                .cloned()
                .map(|range| (candidate.page, range))
                .collect();
            (table, locations, vec![candidate.page])
        };
        locations.sort_by_key(|(page, range)| (*page, range.start, range.end));
        let mut grouped = Vec::<(u32, Range<usize>)>::new();
        for (page, range) in locations {
            // Preserve native text order inside each independently verified page.
            if let Some((prior_page, previous)) = grouped.last_mut()
                && *prior_page == page
                && range.start <= previous.end.saturating_add(45)
                && range.end - previous.start <= 600
            {
                previous.end = previous.end.max(range.end);
            } else {
                grouped.push((page, range));
            }
        }
        if grouped.len() > 10 || grouped.iter().any(|(_, range)| range.len() > 600) {
            return Ok(CategoryLookup::Unresolved);
        }
        let passages = grouped
            .into_iter()
            .map(|(page, range)| {
                let text = pages
                    .iter()
                    .find(|original| original.page == page)
                    .and_then(|original| original.text.get(range.clone()))
                    .ok_or(TextIndexError::HitExpired)?
                    .to_owned();
                Ok::<_, TextIndexError>(AnswerPassage {
                    text,
                    location: EvidenceLocator::new(
                        space,
                        authorization,
                        &hit,
                        SemanticPart::Pdf {
                            page,
                            byte_range: range,
                        },
                    )?,
                    matched_terms: 0,
                })
            })
            .collect::<Result<_, _>>()?;
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(CategoryLookup::Found {
            table,
            passages,
            pages: physical_pages,
        })
    }

    /// Reread the table geometry from the version and authorized source used
    /// for the selected table passage. Callers must match the prepared bytes.
    pub(crate) fn read_located_table(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<NamedPdfTable, TextIndexError> {
        let SemanticPart::PdfTable { page, table, .. } = locator.part else {
            return Err(TextIndexError::HitExpired);
        };
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let (original, view) = pdf_tables::read_table(&source, page, table, cancel)?;
        let caption = pdf_tables::caption_extension(&original, &view)
            .map(|range| {
                let text = original.text[range.clone()].to_owned();
                let locator = EvidenceLocator::new(
                    space,
                    authorization,
                    &hit,
                    SemanticPart::Pdf {
                        page,
                        byte_range: range,
                    },
                )?;
                Ok::<_, TextIndexError>((locator, text))
            })
            .transpose()?;
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let location = EvidenceLocator::new(
            space,
            authorization,
            &hit,
            SemanticPart::PdfTable {
                page,
                table,
                byte_range: 0..view.text.len(),
            },
        )?;
        Ok(NamedPdfTable {
            location,
            table: LocatedPdfTable { view, caption },
        })
    }

    /// Check that the selected table has one visible caption in the exact PDF.
    /// A whole-column claim also requires complete text coverage of the PDF.
    pub(crate) fn verify_table_scope(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        number: u32,
        whole_column: bool,
        cancel: &Cancellation,
    ) -> Result<bool, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let pages = catalog.indexed_pdf_pages(&hit.hit)?;
        if whole_column && !complete_pdf_text(&hit, pages.len()) {
            return Ok(false);
        }
        let mut captions = pages.iter().flat_map(|page| {
            page.text.lines().filter_map(move |line| {
                jwm_pdf::has_table_caption(line, Some(number)).then_some(page.page)
            })
        });
        let unique = captions.next() == locator.part().page() && captions.next().is_none();
        let continues = whole_column
            && pages
                .iter()
                .any(|page| pdf_tables::has_continued_table(&page.text, number));
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(unique && !continues)
    }

    /// An unaddressed PDF could be another source for the printed number.
    /// Incomplete indexing cannot rule out that competing scope.
    pub(crate) fn could_contain_table(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        number: u32,
        cancel: &Cancellation,
    ) -> Result<bool, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let pages = catalog.indexed_pdf_pages(&hit.hit)?;
        let possible = !complete_pdf_text(&hit, pages.len())
            || pages.iter().any(|page| {
                jwm_pdf::has_table_caption(&page.text, Some(number))
                    || pdf_tables::has_continued_table(&page.text, number)
            });
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(possible)
    }

    /// Assemble only an explicitly complete, adjacent run of numbered table
    /// parts, with current physical declarations and identical column paths.
    pub(crate) fn read_multipart_table(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        number: u32,
        cancel: &Cancellation,
    ) -> Result<Option<MultipartPdfTable>, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        if hit.kind() != Kind::Pdf {
            return Ok(None);
        }
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let indexed = catalog.indexed_pdf_pages(&hit.hit)?;
        if !complete_pdf_text(&hit, indexed.len())
            || indexed
                .iter()
                .enumerate()
                .any(|(index, page)| page.page != index as u32 + 1)
        {
            return Ok(None);
        }
        let pages = indexed
            .into_iter()
            .map(|page| (page.page, page.text))
            .collect::<Vec<_>>();
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let Some(assembled) = pdf_tables::read_multipart(&source, &pages, number, cancel)? else {
            return Ok(None);
        };
        let mut parts = Vec::with_capacity(assembled.parts.len());
        for table in assembled.parts {
            let location = EvidenceLocator::new(
                space,
                authorization,
                &hit,
                SemanticPart::PdfTable {
                    page: table.page,
                    table: table.ordinal,
                    byte_range: 0..table.view.text.len(),
                },
            )?;
            let caption = table
                .caption
                .map(|(range, text)| {
                    EvidenceLocator::new(
                        space,
                        authorization,
                        &hit,
                        SemanticPart::Pdf {
                            page: table.page,
                            byte_range: range,
                        },
                    )
                    .map(|locator| (locator, text))
                })
                .transpose()?;
            parts.push(NamedPdfTable {
                location,
                table: LocatedPdfTable {
                    view: table.view,
                    caption,
                },
            });
        }
        let declarations = assembled
            .declarations
            .into_iter()
            .map(|(page, range, text)| {
                EvidenceLocator::new(
                    space,
                    authorization,
                    &hit,
                    SemanticPart::Pdf {
                        page,
                        byte_range: range,
                    },
                )
                .map(|locator| (locator, text))
            })
            .collect::<Result<Vec<_>, TextIndexError>>()?;
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(Some(MultipartPdfTable {
            parts,
            declarations,
        }))
    }

    /// Find two visible numbered tables in the single exact PDF authorized by
    /// a prepared source. Neither table is admitted from a different edition.
    pub(crate) fn read_named_table_pair(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        numbers: [u32; 2],
        cancel: &Cancellation,
    ) -> Result<Option<[NamedPdfTable; 2]>, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        if hit.kind() != Kind::Pdf {
            return Ok(None);
        }
        let catalog = self
            .0
            .existing_catalog(hit.root())?
            .ok_or(TextIndexError::NotIndexed)?;
        let mut found = [false; 2];
        let pages: Vec<_> = catalog
            .indexed_pdf_pages(&hit.hit)?
            .into_iter()
            .filter_map(|page| {
                let [left, right] =
                    numbers.map(|number| jwm_pdf::has_table_caption(&page.text, Some(number)));
                found[0] |= left;
                found[1] |= right;
                (left || right).then_some(page.page)
            })
            .collect();
        if found != [true, true] {
            return Ok(None);
        }
        let source = self.0.confirm(store, space, &hit, cancel)?;
        let Some([left, right]) = pdf_tables::read_pair(&source, &pages, numbers, cancel)? else {
            return Ok(None);
        };
        let locate = |table: pdf_tables::NamedTable| {
            let location = EvidenceLocator::new(
                space,
                authorization,
                &hit,
                SemanticPart::PdfTable {
                    page: table.page,
                    table: table.ordinal,
                    byte_range: 0..table.view.text.len(),
                },
            )?;
            let caption = table
                .caption
                .map(|(range, text)| {
                    let source = EvidenceLocator::new(
                        space,
                        authorization,
                        &hit,
                        SemanticPart::Pdf {
                            page: table.page,
                            byte_range: range,
                        },
                    )?;
                    Ok::<_, TextIndexError>((source, text))
                })
                .transpose()?;
            Ok::<_, TextIndexError>(NamedPdfTable {
                location,
                table: LocatedPdfTable {
                    view: table.view,
                    caption,
                },
            })
        };
        let pair = [locate(left)?, locate(right)?];
        self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(Some(pair))
    }

    /// Open the exact original descriptor for a previously verified locator.
    /// Reading this source does not collect or register a Knowledge document.
    pub fn confirm_located_source(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<jwm_file_core::PreviewSource, TextIndexError> {
        let (authorization, hit) = self.located_hit(store, space, locator, cancel)?;
        let source = self.0.confirm(store, space, &hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(source)
    }

    fn located_hit(
        &self,
        store: &Store,
        space: SpaceId,
        locator: &EvidenceLocator,
        cancel: &Cancellation,
    ) -> Result<(i64, TextHit), TextIndexError> {
        check_active(cancel)?;
        if !locator.is_valid() {
            return Err(TextIndexError::HitExpired);
        }
        let (authorization, roots) = store.root_authorization(space)?;
        if locator.space != space.cache_key() || locator.authorization != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let root = roots
            .into_iter()
            .find(|root| {
                root.path.as_os_str().as_bytes() == locator.root_path
                    && root.identity == locator.root_identity
            })
            .ok_or(TextIndexError::RootNotAuthorized)?;
        let generation = self.0.root_generation(&root, None)?;
        let scope = generation
            .scope
            .as_ref()
            .filter(|scope| scope.is_indexed())
            .ok_or(TextIndexError::NotIndexed)?;
        let catalog = self
            .0
            .existing_catalog(&root)?
            .ok_or(TextIndexError::NotIndexed)?;
        let hit = catalog
            .research_hit_at(scope, locator.relative_path())?
            .filter(|hit| {
                hit.version_key().as_slice() == locator.version_key()
                    && (hit.kind == Kind::Pdf) == locator.part.page().is_some()
            })
            .ok_or(TextIndexError::HitExpired)?;
        Ok((authorization, TextHit::from_catalog(space, root, hit)))
    }

    /// Preserve a ranked source anchor and add complementary passages from
    /// the same verified revision.
    pub(crate) fn answer_passages(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        query: (&str, &[String]),
        preferred: Option<&SemanticEvidence>,
        cancel: &Cancellation,
    ) -> Result<Option<AnswerPassages>, TextIndexError> {
        let (question, terms) = query;
        let (authorization, _) = store.root_authorization(space)?;
        let source = self.0.confirm(store, space, hit, cancel)?;
        let (parts, _) =
            self.source_parts_with_limit(hit, &source, super::TEXT_BODY_INDEX_BYTES, cancel)?;
        let mut passages = Vec::new();
        let english = hit.question_tokenizer() == Some(QuestionTokenizer::EnglishPorter);
        for (page, text) in &parts {
            check_active(cancel)?;
            collect_passages(&mut passages, *page, text);
        }
        let mut page_matches = BTreeMap::new();
        if english {
            let texts: Vec<_> = parts.iter().map(|(_, text)| text.as_str()).collect();
            let matches = english_question_evidence_batch(&texts, terms, cancel);
            check_active(cancel)?;
            page_matches.extend(parts.iter().map(|(page, _)| *page).zip(matches?));
        }
        let focus = (hit.kind() == Kind::Pdf).then(|| pdf_tables::Focus::parse(question));
        let preferred = preferred.filter(|evidence| {
            evidence.hit.root() == hit.root()
                && evidence.hit.relative_path() == hit.relative_path()
                && evidence.hit.hit.version_key() == hit.hit.version_key()
        });
        let ranked = if focus == Some(pdf_tables::Focus::Ordinary) && english {
            pdf_text::add_wrapped_matches(&parts, terms, &mut page_matches, cancel)?;
            let anchor = preferred.map(|evidence| {
                (
                    evidence.part.page().unwrap_or(0),
                    evidence.part.byte_range(),
                )
            });
            pdf_text::rank(
                &parts,
                &passages,
                &page_matches,
                question,
                terms.len(),
                anchor,
                cancel,
            )?
        } else {
            pdf_text::Ranked::default()
        };
        let mut focused = ranked.initial.into_iter().peekable();
        let expanded = focused.peek().is_some();
        let mut covered = vec![false; terms.len()];
        let mut matches = |page: u32, range: &Range<usize>, text: &str| {
            if let Some(items) = page_matches.get(&page) {
                covered.fill(false);
                let first = items.partition_point(|item| item.range.start < range.start);
                for item in &items[first..] {
                    if item.range.start >= range.end {
                        break;
                    }
                    if item.range.end <= range.end {
                        covered[item.term] = true;
                    }
                }
                return covered.iter().filter(|matched| **matched).count();
            }
            let folded = text.to_lowercase();
            terms
                .iter()
                .filter(|term| folded.contains(term.as_str()))
                .count()
        };
        let mut scored = Vec::with_capacity(passages.len());
        for (offset, passage) in passages.iter().enumerate() {
            check_active(cancel)?;
            let count = matches(passage.page, &passage.range, passage.text);
            scored.push((count, std::cmp::Reverse(offset)));
        }
        let Some(&(best_count, std::cmp::Reverse(best))) = scored.iter().max() else {
            return Ok(None);
        };
        let best = &passages[best];
        let (first_part, first_text, first_count) = if let Some(preferred) = preferred {
            let part = preferred.part.clone();
            let page_number = part.page().unwrap_or(0);
            let range = part.byte_range();
            let text = parts
                .iter()
                .find(|(page, _)| *page == page_number)
                .and_then(|(_, text)| text.get(range.clone()))
                .ok_or(TextIndexError::HitExpired)?;
            (part, text, matches(page_number, &range, text))
        } else if let Some((passage, count)) = focused.next() {
            (passage.part(), passage.text, count)
        } else {
            (best.part(), best.text, best_count)
        };
        let first_range = first_part.byte_range();
        let minimum = best_count.div_ceil(2).max(1);
        let mut second = None;
        for (count, std::cmp::Reverse(offset)) in scored.into_iter().filter(|_| !expanded) {
            check_active(cancel)?;
            if count < minimum {
                continue;
            }
            let passage = &passages[offset];
            // Semantic anchors use overlapping windows. Keep relevant bytes
            // outside the anchor even when their original windows overlap.
            let ranges = if passage.page == first_part.page().unwrap_or(0) {
                [
                    passage.range.start..passage.range.end.min(first_range.start),
                    passage.range.start.max(first_range.end)..passage.range.end,
                ]
            } else {
                [passage.range.clone(), 0..0]
            };
            for range in ranges.into_iter().filter(|range| !range.is_empty()) {
                let mut count = count;
                let mut candidate = Passage {
                    page: passage.page,
                    range: passage.range.clone(),
                    text: passage.text,
                };
                if range != passage.range {
                    let start = range.start - passage.range.start;
                    let end = range.end - passage.range.start;
                    let chunk = &passage.text[start..end];
                    let text = chunk.trim();
                    let start = range.end - chunk.trim_start().len();
                    candidate.range = start..start + text.len();
                    candidate.text = text;
                    count = matches(candidate.page, &candidate.range, text);
                }
                let score = (
                    count,
                    std::cmp::Reverse(offset),
                    std::cmp::Reverse(candidate.range.start),
                );
                if count >= minimum
                    && candidate.text != first_text
                    && second
                        .as_ref()
                        .is_none_or(|(previous, _)| score > *previous)
                {
                    second = Some((score, candidate));
                }
            }
        }
        let build = |part, text: &str, matched_terms| {
            Ok::<_, TextIndexError>(AnswerPassage {
                location: EvidenceLocator::new(space, authorization, hit, part)?,
                text: text.to_owned(),
                matched_terms,
            })
        };
        let mut primary = build(first_part, first_text, first_count)?;
        let mut secondary = second
            .map(|((count, _, _), next)| build(next.part(), next.text, count))
            .transpose()?;
        let mut additional = Vec::new();
        if let Some(focus) = focus {
            let mut pages = Vec::new();
            for (page, text) in &parts {
                let mut offset = 0;
                let mut caption_coverage = 0;
                let mut has_caption = false;
                for line in text.split_inclusive('\n') {
                    let end = offset + line.len();
                    if jwm_pdf::has_table_caption(line, focus.number()) {
                        has_caption = true;
                        caption_coverage =
                            caption_coverage.max(matches(*page, &(offset..end), line));
                    }
                    offset = end;
                }
                if !has_caption || (focus == pdf_tables::Focus::Ordinary && caption_coverage < 2) {
                    continue;
                }
                let coverage = matches(*page, &(0..text.len()), text);
                if coverage != 0 || focus.number().is_some() {
                    pages.push((
                        std::cmp::Reverse(caption_coverage),
                        std::cmp::Reverse(coverage),
                        *page,
                    ));
                }
            }
            let first_page = primary.location.part().page();
            pages.sort_unstable_by_key(|(caption, body, page)| {
                (
                    focus != pdf_tables::Focus::Ordinary && Some(*page) != first_page,
                    *caption,
                    *body,
                    *page,
                )
            });
            let table_minimum = match focus {
                pdf_tables::Focus::Ordinary => 2,
                pdf_tables::Focus::Number(_) => 1,
                _ => minimum,
            };
            if let Some(table) = pdf_tables::best(
                &source,
                &pages,
                pdf_tables::Selection {
                    terms,
                    english,
                    focus,
                    primary_page: first_page,
                    minimum: table_minimum,
                },
                cancel,
            )? && table.matched_terms >= table_minimum
            {
                let pdf_tables::BestTable {
                    part,
                    text,
                    matched_terms: count,
                    caption,
                } = table;
                if focus.prefers_table(part.page() == first_page) {
                    // One page in two reading orders invites duplicate source
                    // ordinals for a quotation that only one view witnesses.
                    // Use the row order for a question about that page's table.
                    primary = build(part, &text, count)?;
                    secondary = None;
                } else if expanded {
                    additional.push(build(part, &text, count)?);
                    if let Some((part, caption)) = caption {
                        let page = part.page().ok_or(TextIndexError::HitExpired)?;
                        let range = part.byte_range();
                        if parts.iter().any(|(number, original)| {
                            *number == page && original.get(range.clone()) == Some(caption.as_str())
                        }) && !plain_ranges_overlap(primary.location.part(), &part)
                        {
                            additional.push(build(
                                part,
                                &caption,
                                matches(page, &range, &caption),
                            )?);
                        }
                    }
                } else if focus == pdf_tables::Focus::Ordinary
                    || secondary
                        .as_ref()
                        .is_none_or(|passage| count >= passage.matched_terms)
                {
                    secondary = Some(build(part, &text, count)?);
                }
            }
        }
        additional.extend(secondary);
        for (passage, count) in focused {
            if additional.len() >= 3 {
                break;
            }
            let part = passage.part();
            if additional
                .iter()
                .all(|previous| !plain_ranges_overlap(previous.location.part(), &part))
            {
                additional.push(build(part, passage.text, count)?);
            }
        }
        self.0.confirm(store, space, hit, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let reserve = ranked
            .reserve
            .into_iter()
            .map(|(passage, count)| build(passage.part(), passage.text, count))
            .collect::<Result<_, _>>()?;
        let mut completions = Vec::new();
        if expanded
            && additional
                .iter()
                .all(|passage| passage.location.part().table_index().is_none())
        {
            for passage in std::iter::once(&primary).chain(&additional) {
                check_active(cancel)?;
                let SemanticPart::Pdf { page, byte_range } = passage.location.part() else {
                    continue;
                };
                let page_text = parts
                    .iter()
                    .find(|(number, _)| number == page)
                    .map(|(_, text)| text.as_str())
                    .ok_or(TextIndexError::HitExpired)?;
                let completed = pdf_text::complete_truncated_list(question, page_text, byte_range)
                    .or_else(|| {
                        pdf_text::cut_sentence_end(page_text, byte_range.end)
                            .map(|end| byte_range.start..end)
                    });
                if let Some(range) = completed {
                    let part = SemanticPart::Pdf {
                        page: *page,
                        byte_range: range.clone(),
                    };
                    completions.push(PassageCompletion {
                        original: passage.location.clone(),
                        updated: EvidenceLocator::new(space, authorization, hit, part)?,
                        text: page_text[range].to_owned(),
                    });
                }
            }
        }
        let mut ordered = Vec::new();
        if focus == Some(pdf_tables::Focus::Ordinary)
            && let Some(topic) = crate::ordered_evidence::topic(question)
        {
            for (page, text) in &parts {
                check_active(cancel)?;
                for range in crate::ordered_evidence::ranges(text, &topic) {
                    let part = SemanticPart::Pdf {
                        page: *page,
                        byte_range: range.clone(),
                    };
                    ordered.push(build(part, &text[range], 0)?);
                }
                if ordered.len() >= 2 {
                    break;
                }
            }
        }
        let mut comparisons = Vec::new();
        if focus == Some(pdf_tables::Focus::Ordinary)
            && let Some(request) = crate::comparison_evidence::Request::parse(question)
            && let Some((first_page, opening)) = parts.first()
        {
            let alias = crate::comparison_evidence::alias(opening, &request);
            let alias_text = alias.as_ref().map(|a| &opening[a.range.clone()]);
            if request.scope_matches(opening, alias_text) {
                let pair = alias.as_ref().map_or(&request.pair, |a| &a.pair);
                for (page, text) in &parts {
                    check_active(cancel)?;
                    for range in crate::comparison_evidence::results(text, pair) {
                        let binding = alias
                            .as_ref()
                            .map(|a| {
                                let part = SemanticPart::Pdf {
                                    page: *first_page,
                                    byte_range: a.range.clone(),
                                };
                                build(part, &opening[a.range.clone()], 0)
                            })
                            .transpose()?;
                        let part = SemanticPart::Pdf {
                            page: *page,
                            byte_range: range.clone(),
                        };
                        comparisons.push(ComparisonEvidence {
                            binding,
                            results: build(part, &text[range], 0)?,
                            pair: pair.clone(),
                        });
                    }
                    if comparisons.len() >= 2 {
                        break;
                    }
                }
            }
        }
        let mut training = None;
        if focus == Some(pdf_tables::Focus::Ordinary)
            && let Some(request) = crate::training_evidence::Request::parse(question)
            && parts
                .first()
                .is_some_and(|(_, page)| request.matches_heading(page))
        {
            let mut supervision = Vec::new();
            let mut regimes = Vec::new();
            for (page, text) in &parts {
                check_active(cancel)?;
                if supervision.len() <= 1 {
                    for range in crate::training_evidence::supervision(text, &request) {
                        supervision.push((*page, text.as_str(), range));
                    }
                }
                if regimes.len() <= 1 {
                    for range in crate::training_evidence::regimes(text, &request) {
                        regimes.push((*page, text.as_str(), range));
                    }
                }
                if supervision.len() > 1 || regimes.len() > 1 {
                    break;
                }
            }
            if let ([(method_page, method_text, method)], [(regime_page, regime_text, regime)]) =
                (supervision.as_slice(), regimes.as_slice())
            {
                let pdf = |page, range| SemanticPart::Pdf {
                    page,
                    byte_range: range,
                };
                let components =
                    crate::training_evidence::component_binding(method_text, method.start)
                        .map(|range| {
                            build(pdf(*method_page, range.clone()), &method_text[range], 0)
                        })
                        .transpose()?;
                training = Some(TrainingEvidence {
                    required: [
                        build(
                            pdf(*method_page, method.clone()),
                            &method_text[method.clone()],
                            0,
                        )?,
                        build(
                            pdf(*regime_page, regime.clone()),
                            &regime_text[regime.clone()],
                            0,
                        )?,
                    ],
                    components,
                });
            }
        }
        let mut facts = Vec::new();
        let mut fact_unavailable = false;
        if focus == Some(pdf_tables::Focus::Ordinary)
            && let Some(request) = crate::fact_evidence::Request::parse(question)
        {
            use crate::fact_evidence::{Request, explicitly_unavailable, proofs, task_alias};
            let binding = if let Request::Dataset { task } = &request {
                let alias = parts
                    .iter()
                    .try_fold(None::<String>, |prior, (_, text)| {
                        let next = task_alias(text, task)?;
                        if prior
                            .as_ref()
                            .zip(next.as_ref())
                            .is_some_and(|(one, two)| one != two)
                        {
                            return Err("Conflicting task abbreviations");
                        }
                        Ok(prior.or(next))
                    })
                    .ok()
                    .flatten();
                alias.map(|alias| (task.clone(), alias))
            } else {
                None
            };
            for (page, text) in &parts {
                check_active(cancel)?;
                fact_unavailable |= explicitly_unavailable(text, &request);
                for range in proofs(
                    text,
                    &request,
                    binding.as_ref().map(|(_, alias)| alias.as_str()),
                ) {
                    let part = SemanticPart::Pdf {
                        page: *page,
                        byte_range: range.clone(),
                    };
                    facts.push(FactEvidence {
                        passage: build(part, &text[range], 0)?,
                        task_binding: binding.clone(),
                    });
                }
                if facts.len() >= 2 {
                    break;
                }
            }
        }
        Ok(Some(AnswerPassages {
            primary,
            supplements: additional,
            reserve,
            ordered,
            comparisons,
            training,
            facts,
            fact_unavailable,
            completions,
        }))
    }

    fn source_parts_with_limit(
        &self,
        hit: &TextHit,
        source: &jwm_file_core::PreviewSource,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<(Vec<(u32, String)>, bool), TextIndexError> {
        if hit.kind() == Kind::Pdf {
            let catalog = self
                .0
                .existing_catalog(hit.root())?
                .ok_or(TextIndexError::NotIndexed)?;
            let pages = catalog.indexed_pdf_pages(&hit.hit)?;
            source
                .verify(cancel)
                .map_err(|_| TextIndexError::HitExpired)?;
            let mut partial = !matches!(
                hit.pdf_coverage(),
                Some(PdfCoverage::Extracted {
                    truncated: false,
                    ..
                })
            );
            let mut used = 0;
            let mut parts = Vec::new();
            for mut page in pages {
                check_active(cancel)?;
                let cap = limit - used;
                if page.text.len() > cap {
                    page.text.truncate(page.text.floor_char_boundary(cap));
                    partial = true;
                }
                used += page.text.len();
                if !page.text.is_empty() {
                    parts.push((page.page, page.text));
                }
            }
            return Ok((parts, partial));
        }
        let length = source.version().byte_len();
        let input = source
            .clone_input()
            .map_err(|_| TextIndexError::HitExpired)?;
        let mut bytes = vec![0; length.min(limit as u64) as usize];
        let mut offset = 0;
        while offset < bytes.len() {
            check_active(cancel)?;
            let end = (offset + 8192).min(bytes.len());
            match input.read_at(&mut bytes[offset..end], offset as u64) {
                Ok(0) => return Err(TextIndexError::HitExpired),
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(TextIndexError::HitExpired),
            }
        }
        source.verify(cancel).map_err(|error| match error {
            jwm_file_core::PreviewError::Cancelled => TextIndexError::Cancelled,
            _ => TextIndexError::HitExpired,
        })?;
        let partial = length > limit as u64;
        if bytes
            .iter()
            .any(|byte| (*byte < 0x20 && !matches!(byte, b'\n' | b'\r' | b'\t')) || *byte == 0x7f)
        {
            return Ok((Vec::new(), true));
        }
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) if partial && error.utf8_error().error_len().is_none() => {
                let edge = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(edge);
                String::from_utf8(bytes).map_err(|_| TextIndexError::HitExpired)?
            }
            Err(_) => return Ok((Vec::new(), true)),
        };
        Ok((vec![(0, text)], partial))
    }
}

pub(crate) fn plain_ranges_overlap(left: &SemanticPart, right: &SemanticPart) -> bool {
    matches!((left, right), (
        SemanticPart::Pdf { page: a, byte_range: first },
        SemanticPart::Pdf { page: b, byte_range: second },
    ) if a == b && first.start < second.end && second.start < first.end)
}

#[derive(Clone)]
struct Passage<'a> {
    page: u32,
    range: Range<usize>,
    text: &'a str,
}

impl Passage<'_> {
    fn part(&self) -> SemanticPart {
        let byte_range = self.range.clone();
        if self.page == 0 {
            SemanticPart::Text { byte_range }
        } else {
            SemanticPart::Pdf {
                page: self.page,
                byte_range,
            }
        }
    }
}

fn collect_passages<'a>(passages: &mut Vec<Passage<'a>>, page: u32, content: &'a str) {
    collect_passages_from(passages, page, content, 0);
}

fn collect_passages_from<'a>(
    passages: &mut Vec<Passage<'a>>,
    page: u32,
    content: &'a str,
    offset: usize,
) {
    let mut start = 0;
    while start < content.len() {
        let hard_end = content.floor_char_boundary(start + CHUNK_BYTES);
        let end = if hard_end == content.len() {
            hard_end
        } else {
            choose_semantic_split(content, start, hard_end)
        };
        let chunk = &content[start..end];
        let text = chunk.trim();
        if !text.is_empty() {
            let first = offset + end - chunk.trim_start().len();
            let range = first..first + text.len();
            let passage = Passage { page, range, text };
            if let Some(previous) = passages.last_mut().filter(|previous| {
                previous.page == page && previous.range.start == passage.range.start
            }) {
                *previous = passage;
            } else {
                passages.push(passage);
            }
        }
        if end == content.len() {
            break;
        }
        let target_next = content.ceil_char_boundary(end.saturating_sub(OVERLAP_BYTES));
        let next = choose_overlap_start(content, start, target_next);
        start = if next > start {
            next
        } else {
            content.ceil_char_boundary((start + 1).min(content.len()))
        };
    }
}

/// Prefer natural structural boundaries (headings, paragraphs, lines, sentences,
/// whitespace) in the upper 40% of the chunk window so passages stay semantically
/// coherent while preserving verbatim source UTF-8 byte offsets.
fn choose_semantic_split(content: &str, start: usize, hard_end: usize) -> usize {
    let min_end = content.ceil_char_boundary(start + (CHUNK_BYTES * 3) / 5);
    if min_end >= hard_end {
        return hard_end;
    }
    let window = &content[min_end..hard_end];
    // 1. Markdown heading boundary (`\n#`)
    if let Some(pos) = window.rfind("\n#") {
        return min_end + pos + 1;
    }
    // 2. Paragraph break (`\n\n`)
    if let Some(pos) = window.rfind("\n\n") {
        return min_end + pos + 2;
    }
    // 3. Single line break (`\n`)
    if let Some(pos) = window.rfind('\n') {
        return min_end + pos + 1;
    }
    // 4. Sentence terminator (CJK or ASCII followed by whitespace)
    for (idx, ch) in window.char_indices().rev() {
        let after = idx + ch.len_utf8();
        if matches!(ch, '。' | '！' | '？') {
            return min_end + after;
        }
        if matches!(ch, '.' | '!' | '?')
            && window[after..]
                .chars()
                .next()
                .is_none_or(|next| next.is_whitespace())
        {
            return min_end + after;
        }
    }
    // 5. Whitespace boundary
    if let Some(pos) = window.rfind(|ch: char| ch.is_whitespace()) {
        return min_end + pos + 1;
    }
    hard_end
}

fn choose_overlap_start(content: &str, previous_start: usize, target: usize) -> usize {
    let min_back = content.ceil_char_boundary(
        target
            .saturating_sub(OVERLAP_BYTES / 3)
            .max(previous_start.saturating_add(1)),
    );
    if min_back >= target {
        return target;
    }
    let lookback = &content[min_back..target];
    if let Some(pos) = lookback.rfind('\n') {
        let candidate = min_back + pos + 1;
        if candidate > previous_start && candidate < target {
            return candidate;
        }
    }
    if target > 0
        && !content[..target].ends_with(|ch: char| ch.is_whitespace())
        && let Some(pos) = lookback.rfind(|ch: char| ch.is_whitespace())
    {
        let candidate = min_back + pos + 1;
        if candidate > previous_start && candidate < target {
            return candidate;
        }
    }
    target
}

fn prefix_passages(parts: &[(u32, String)]) -> Vec<Passage<'_>> {
    let mut budget = SEMANTIC_PREFIX_BYTES;
    let mut passages = Vec::new();
    for (page, text) in parts {
        let prefix = text.floor_char_boundary(budget);
        collect_passages(&mut passages, *page, &text[..prefix]);
        budget -= prefix;
    }
    passages
}

fn deeper_passages(parts: &[(u32, String)]) -> Vec<Passage<'_>> {
    let mut head = prefix_passages(parts);
    let mut passages = head.split_off(head.len().min(MAX_DOCUMENT_CHUNKS));
    let mut budget = SEMANTIC_PREFIX_BYTES;
    for (page, text) in parts {
        let prefix = text.floor_char_boundary(budget);
        collect_passages_from(&mut passages, *page, &text[prefix..], prefix);
        budget -= prefix;
    }
    passages.sort_by_key(|passage| (passage.page, passage.range.start));
    let mut seen: HashSet<_> = head.iter().map(|passage| passage.text).collect();
    passages.retain(|passage| seen.insert(passage.text));
    passages
}

fn retain_passage_coverage(passages: &mut Vec<Passage<'_>>, limit: usize) {
    if passages.len() <= limit {
        return;
    }
    let total = passages.len();
    if limit == 1 {
        let final_passage = passages.pop().unwrap();
        passages.clear();
        passages.push(final_passage);
        return;
    }
    let mut selected = (0..limit)
        .map(|index| index * (total - 1) / (limit - 1))
        .peekable();
    let mut position = 0;
    passages.retain(|_| {
        let keep = selected.next_if_eq(&position).is_some();
        position += 1;
        keep
    });
}

fn encode(
    provider: &mut dyn EmbeddingProvider,
    model: &EmbeddingModel,
    kind: EmbeddingInput,
    inputs: &[&str],
    cancel: &Cancellation,
) -> Result<Vec<Vec<f32>>, SemanticError> {
    check_active(cancel)?;
    let mut vectors = provider.embed(kind, inputs, cancel)?;
    check_active(cancel)?;
    if model != &provider.model() || vectors.len() != inputs.len() {
        return Err(EmbeddingError::InvalidOutput.into());
    }
    for vector in &mut vectors {
        let norm = vector
            .iter()
            .map(|value| f64::from(*value).powi(2))
            .sum::<f64>()
            .sqrt();
        if vector.len() != model.dimensions || !norm.is_finite() || norm == 0. {
            return Err(EmbeddingError::InvalidOutput.into());
        }
        for value in vector {
            *value = (f64::from(*value) / norm) as f32;
        }
    }
    Ok(vectors)
}

struct Snapshot {
    authorization: i64,
    generations: Vec<RootGeneration>,
}

impl Snapshot {
    fn observe(
        index: &TextIndex,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        cancel: &Cancellation,
    ) -> Result<Self, TextIndexError> {
        let (authorization, current) = store.root_authorization(space)?;
        if current != roots {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let mut generations = Vec::with_capacity(roots.len());
        for root in roots {
            check_active(cancel)?;
            generations.push(index.root_generation(root, None)?);
        }
        Ok(Self {
            authorization,
            generations,
        })
    }

    fn verify(
        &self,
        index: &TextIndex,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        cancel: &Cancellation,
    ) -> Result<(), TextIndexError> {
        for generation in &self.generations {
            check_active(cancel)?;
            index.root_generation(&generation.root, Some(generation))?;
        }
        let (authorization, current) = store.root_authorization(space)?;
        if authorization != self.authorization || current != roots {
            return Err(TextIndexError::CursorExpired);
        }
        check_active(cancel)
    }

    fn topology(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update([SOURCE_PLAN_REVISION]);
        hash.update(self.authorization.to_le_bytes());
        for generation in &self.generations {
            for value in [
                generation.root.path.as_os_str().as_bytes(),
                generation.root.identity.as_slice(),
            ] {
                hash.update(value.len().to_le_bytes());
                hash.update(value);
            }
        }
        hash.finalize().into()
    }

    fn key(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(self.topology());
        for generation in &self.generations {
            hash.update([match generation.state {
                RootState::Indexed => 2,
                RootState::Unindexed => 1,
                RootState::Unavailable => 0,
            }]);
            hash.update([u8::from(generation.scope.is_some())]);
            if let Some(scope) = &generation.scope {
                hash.update(scope.revision_key());
            }
            hash.update([u8::from(generation.database.is_some())]);
            if let Some(db) = &generation.database {
                for identity in [&db.directory, &db.file] {
                    hash.update(identity.device.to_le_bytes());
                    hash.update(identity.inode.to_le_bytes());
                    let created = identity
                        .created
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
                    hash.update([u8::from(created.is_some())]);
                    if let Some(created) = created {
                        hash.update(created.as_secs().to_le_bytes());
                        hash.update(created.subsec_nanos().to_le_bytes());
                    }
                }
            }
        }
        hash.finalize().into()
    }
}

struct SearchContext<'a> {
    index: &'a TextIndex,
    store: &'a Store,
    space: SpaceId,
    roots: &'a [Root],
    snapshot: &'a Snapshot,
    kind: Option<Kind>,
    cancel: &'a Cancellation,
    catalogs: RefCell<Vec<Option<Catalog>>>,
}

#[derive(Default)]
struct Ranked {
    exact: bool,
    name_rank: Option<ResearchRank>,
    score: usize,
    lexical: Option<TextHit>,
    semantic: Option<Candidate>,
}

impl SearchContext<'_> {
    fn can_retain(
        &self,
        candidate: &Candidate,
        facets: &mut Option<Facets<'_>>,
    ) -> Result<bool, TextIndexError> {
        // A detached or replaced root cannot donate candidates to the current
        // rank list. Isolated legacy builds have no witness for a PDF page.
        let generation = self
            .snapshot
            .generations
            .get(candidate.key.root)
            .ok_or(TextIndexError::CursorExpired)?;
        if generation.state != RootState::Indexed
            || (candidate.part.page().is_some() && candidate.pdf_digest.is_none())
        {
            return Ok(false);
        }
        let Some(hit) = self.scoped_hit_at(&candidate.key, facets)? else {
            return Ok(false);
        };
        if hit.hit.version_key() != candidate.version {
            return Ok(false);
        }
        match self
            .index
            .confirm(self.store, self.space, &hit, self.cancel)
        {
            Ok(_) => {}
            Err(TextIndexError::HitExpired) => return Ok(false),
            Err(error) => return Err(error),
        }
        if let Some(page) = candidate.part.page() {
            let text = self.with_catalog(candidate.key.root, generation, |catalog| {
                read_pdf_range(catalog, &hit, page, candidate.part.byte_range())
            })?;
            return Ok(text.is_some_and(|text| {
                let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
                candidate.pdf_digest == Some(digest)
            }));
        }
        Ok(true)
    }

    fn fuse(
        &self,
        query: &str,
        lexical: Vec<TextHit>,
        semantic: Vec<Candidate>,
        limit: usize,
        facets: &mut Option<Facets<'_>>,
    ) -> Result<(Vec<TextHit>, Vec<SemanticEvidence>), TextIndexError> {
        let mut ranked = BTreeMap::<DocumentKey, Ranked>::new();
        // The catalog has already ranked exact titles, filenames and tags.
        // Preserve that order and explicit source-name intent through fusion.
        for (rank, hit) in lexical.into_iter().enumerate() {
            let root = self
                .roots
                .iter()
                .position(|root| root == hit.root())
                .ok_or(TextIndexError::CursorExpired)?;
            let key = DocumentKey {
                root,
                relative: hit.relative_path().to_path_buf(),
            };
            let entry = ranked.entry(key).or_default();
            entry.name_rank = hit.is_exact_name_match().then_some(hit.rank);
            entry.lexical = Some(hit);
            entry.score += reciprocal_rank(rank);
        }
        for (rank, candidate) in semantic.into_iter().enumerate() {
            let entry = ranked.entry(candidate.key.clone()).or_default();
            entry.semantic = Some(candidate);
            entry.score += reciprocal_rank(rank);
        }
        let query_path = Path::new(query.trim());
        for (ordinal, generation) in self.snapshot.generations.iter().enumerate() {
            if generation.state != RootState::Indexed {
                continue;
            }
            let relative = if query_path.is_absolute() {
                query_path.strip_prefix(&generation.root.path).ok()
            } else {
                Some(query_path)
            };
            if let Some(relative) = relative.filter(|path| !path.as_os_str().is_empty()) {
                let key = DocumentKey {
                    root: ordinal,
                    relative: relative.to_path_buf(),
                };
                if let Some(hit) = self.scoped_hit_at(&key, facets)?
                    && self.kind.is_none_or(|kind| kind == hit.kind())
                {
                    let entry = ranked.entry(key).or_default();
                    entry.exact = true;
                    entry.lexical.get_or_insert(hit);
                }
            }
        }
        let mut ranked: Vec<_> = ranked.into_iter().collect();
        ranked.sort_by(|(left_key, left), (right_key, right)| {
            right
                .exact
                .cmp(&left.exact)
                .then_with(|| {
                    left.name_rank
                        .unwrap_or(ResearchRank::Lexical)
                        .cmp(&right.name_rank.unwrap_or(ResearchRank::Lexical))
                })
                .then_with(|| right.score.cmp(&left.score))
                .then_with(|| left_key.cmp(right_key))
        });
        let mut hits = Vec::with_capacity(limit);
        let mut evidence = Vec::new();
        for (key, ranked) in ranked {
            check_active(self.cancel)?;
            let lexical = ranked.lexical.is_some();
            let hit = match ranked.lexical {
                Some(hit) => Some(hit),
                None => self.scoped_hit_at(&key, facets)?,
            };
            let Some(hit) = hit else {
                continue;
            };
            if self.kind.is_some_and(|kind| kind != hit.kind()) {
                continue;
            }
            match self
                .index
                .confirm(self.store, self.space, &hit, self.cancel)
            {
                Ok(_) => {}
                Err(TextIndexError::HitExpired) => continue,
                Err(error) => return Err(error),
            }
            let current = ranked
                .semantic
                .filter(|match_| match_.version == hit.hit.version_key());
            if let Some(candidate) = current {
                evidence.push(SemanticEvidence {
                    hit: hit.clone(),
                    part: candidate.part,
                });
            } else if !lexical {
                continue;
            }
            hits.push(hit);
            if hits.len() == limit {
                break;
            }
        }
        Ok((hits, evidence))
    }

    fn scoped_hit_at(
        &self,
        key: &DocumentKey,
        facets: &mut Option<Facets<'_>>,
    ) -> Result<Option<TextHit>, TextIndexError> {
        if let Some(facets) = facets {
            facets.hit_at(self, key)
        } else {
            self.hit_at(key)
        }
    }

    fn hit_at(&self, key: &DocumentKey) -> Result<Option<TextHit>, TextIndexError> {
        let (generation, scope) = self.catalog_scope(key)?;
        self.with_catalog(key.root, generation, |catalog| {
            Ok(catalog
                .research_hit_at(scope, &key.relative)?
                .map(|hit| TextHit::from_catalog(self.space, generation.root.clone(), hit)))
        })
    }

    fn with_catalog<T>(
        &self,
        root: usize,
        generation: &RootGeneration,
        run: impl FnOnce(&Catalog) -> Result<T, TextIndexError>,
    ) -> Result<T, TextIndexError> {
        let mut catalogs = self.catalogs.borrow_mut();
        let slot = catalogs
            .get_mut(root)
            .ok_or(TextIndexError::CursorExpired)?;
        if slot.is_none() {
            *slot = Some(self.open_catalog(generation)?);
        }
        run(slot.as_ref().expect("catalog just opened"))
    }

    fn catalog_scope(
        &self,
        key: &DocumentKey,
    ) -> Result<(&RootGeneration, &jwm_content_index::Scope), TextIndexError> {
        let generation = self
            .snapshot
            .generations
            .get(key.root)
            .ok_or(TextIndexError::CursorExpired)?;
        let scope = generation
            .scope
            .as_ref()
            .filter(|scope| scope.is_indexed())
            .ok_or(TextIndexError::CursorExpired)?;
        Ok((generation, scope))
    }

    fn open_catalog(&self, generation: &RootGeneration) -> Result<Catalog, TextIndexError> {
        self.index
            .existing_catalog(&generation.root)?
            .ok_or(TextIndexError::NotIndexed)
    }
}

fn complete_pdf_text(hit: &TextHit, stored_pages: usize) -> bool {
    matches!(hit.pdf_coverage(), Some(jwm_content_index::PdfCoverage::Extracted {
        page_count, examined_pages, text_pages, truncated: false,
    }) if page_count == examined_pages && page_count == text_pages && stored_pages == page_count as usize)
}

fn read_pdf_range(
    catalog: &Catalog,
    hit: &TextHit,
    page: u32,
    range: Range<usize>,
) -> Result<Option<String>, TextIndexError> {
    Ok(catalog
        .indexed_pdf_page(&hit.hit, page)?
        .and_then(|page| page.text.get(range).map(str::to_owned)))
}

fn reciprocal_rank(rank: usize) -> usize {
    1_000_000 / (61 + rank)
}
