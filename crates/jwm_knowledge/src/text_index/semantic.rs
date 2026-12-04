//! Optional local hybrid retrieval for version-checked research catalogs.

mod cache;
mod ollama;

use super::{
    Catalog, Kind, PdfCoverage, RootGeneration, RootState, TextHit, TextIndex, TextIndexError,
    TextPageRequest, TextSearchPage, check_active,
};
use crate::store::{Root, SpaceId, Store};
use cache::{Candidate, DocumentKey, Publication};
use jwm_content_index::{SEARCH_RESULT_LIMIT, TEXT_BODY_INDEX_BYTES, research_terms};
use jwm_file_core::Cancellation;
use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap, ffi::OsStr, fmt, io, ops::Range, os::unix::ffi::OsStrExt, path::Path,
    time::UNIX_EPOCH,
};

pub use ollama::{LocalOllama, OLLAMA_MODEL, OLLAMA_MODEL_DIGEST};

const MAX_DOCUMENTS: usize = 20_000;
const MAX_CHUNKS: usize = 32_000;
const MAX_CANDIDATES: usize = SEARCH_RESULT_LIMIT * 2;
const CHUNK_BYTES: usize = 1200;
const OVERLAP_BYTES: usize = 192;
const MAX_DOCUMENT_CHUNKS: usize = 64;
const EMBEDDING_BATCH: usize = 16;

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
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SemanticPart {
    Text { byte_range: Range<usize> },
    Pdf { page: u32, byte_range: Range<usize> },
}

impl SemanticPart {
    pub fn page(&self) -> Option<u32> {
        match self {
            Self::Text { .. } => None,
            Self::Pdf { page, .. } => Some(*page),
        }
    }

    pub fn byte_range(&self) -> Range<usize> {
        match self {
            Self::Text { byte_range } | Self::Pdf { byte_range, .. } => byte_range.clone(),
        }
    }
}

/// A retrieval location in an exact, confirmed indexed source revision.
#[derive(Clone, Debug)]
pub struct SemanticEvidence {
    hit: TextHit,
    part: SemanticPart,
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
        self.version == 1
            && self.revision.len() == 56
            && self.part.page() != Some(0)
            && range.end <= TEXT_BODY_INDEX_BYTES
            && range
                .end
                .checked_sub(range.start)
                .is_some_and(|len| (1..=CHUNK_BYTES).contains(&len))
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
            previous.model == publication.model
                && previous.topology == publication.topology
                && !previous.coverage.partial
        });
        let mut cursor = None;
        'catalog: loop {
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
                check_active(cancel)?;
                if !matches!(hit.kind(), Kind::Note | Kind::Pdf) {
                    continue;
                }
                if publication.coverage.documents == MAX_DOCUMENTS
                    || publication.coverage.chunks == MAX_CHUNKS
                {
                    publication.coverage.partial = true;
                    break 'catalog;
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
                let remaining = MAX_CHUNKS - publication.coverage.chunks;
                if reuse && hit.kind() == Kind::Note {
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
                let (parts, partial) = self.source_parts(&hit, source, cancel)?;
                publication.coverage.partial |= partial;
                let mut passages = Vec::new();
                for (page, content) in &parts {
                    collect_passages(
                        &mut passages,
                        *page,
                        content,
                        MAX_DOCUMENT_CHUNKS.min(remaining) + 1,
                    );
                }
                let limit = MAX_DOCUMENT_CHUNKS.min(remaining);
                publication.coverage.partial |= passages.len() > limit;
                passages.truncate(limit);
                for batch in passages.chunks(EMBEDDING_BATCH) {
                    // The pinned read may be followed by edits or revoked access
                    // before a later inference batch. Check again before sending.
                    let (revision, current_roots) = store
                        .root_authorization(space)
                        .map_err(TextIndexError::from)?;
                    if revision != snapshot.authorization || current_roots != roots {
                        return Err(TextIndexError::RootNotAuthorized.into());
                    }
                    self.0.confirm(store, space, &hit, cancel)?;
                    let inputs: Vec<_> = batch.iter().map(|passage| passage.text).collect();
                    let vectors =
                        encode(provider, &model, EmbeddingInput::Passage, &inputs, cancel)?;
                    let mut insert =
                        transaction.prepare("INSERT INTO next_chunks VALUES (?,?,?,?,?,?,?)")?;
                    for (passage, vector) in batch.iter().zip(vectors) {
                        let bytes: Vec<_> = vector.into_iter().flat_map(f32::to_le_bytes).collect();
                        insert.execute(params![
                            ordinal as i64,
                            relative,
                            version,
                            passage.page,
                            passage.range.start as i64,
                            passage.range.end as i64,
                            bytes
                        ])?;
                    }
                }
                publication.coverage.chunks += passages.len();
                publication.coverage.embedded_documents += usize::from(!passages.is_empty());
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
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
        if super::query::parse(query)?.has_filters() {
            return fallback(SemanticStatus::FilteredLexical);
        }
        if !(1..=SEARCH_RESULT_LIMIT).contains(&limit) {
            return Err(TextIndexError::InvalidPageSize);
        }
        if query.len() > jwm_content_index::SEARCH_QUERY_MAX_BYTES {
            return Err(TextIndexError::QueryTooLong);
        }
        let snapshot = Snapshot::observe(self.0, store, space, roots, cancel)?;
        let model = provider.model();
        let ranked = (|| -> Result<_, SemanticError> {
            let Some(mut db) = cache::open(&self.0.0, space, false)? else {
                return Ok(None);
            };
            let read = db.transaction()?;
            let Some(mut publication) = Publication::read(&read)?.filter(|publication| {
                publication.revision == snapshot.key() && publication.model == model.key()
            }) else {
                return Ok(None);
            };
            let candidates = if publication.coverage.chunks == 0 {
                Vec::new()
            } else {
                let mut query_vectors =
                    encode(provider, &model, EmbeddingInput::Query, &[query], cancel)?;
                let vector = query_vectors.pop().ok_or(EmbeddingError::InvalidOutput)?;
                cache::nearest(&read, &vector, cancel)?
            };
            publication.coverage.model = model.name().to_owned();
            Ok(Some((publication.coverage, candidates)))
        })();
        let (coverage, candidates) = match ranked {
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
        let context = SearchContext {
            index: self.0,
            store,
            space,
            roots,
            snapshot: &snapshot,
            cancel,
        };
        let (hits, evidence) = context.fuse(
            query,
            std::mem::take(&mut page.search.hits),
            candidates,
            limit,
        )?;
        page.search.hits = hits;
        page.search.has_more = false;
        page.next_cursor = None;
        snapshot.verify(self.0, store, space, roots, cancel)?;
        Ok(HybridSearch {
            page,
            status: SemanticStatus::Ready(coverage),
            evidence,
        })
    }

    /// Reread a selected retrieval passage against the current, exact source.
    /// PDF byte ranges refer to the bounded canonical text of the physical page.
    pub fn read_evidence(
        &self,
        store: &Store,
        space: SpaceId,
        evidence: &SemanticEvidence,
        cancel: &Cancellation,
    ) -> Result<String, TextIndexError> {
        let source = self.0.confirm(store, space, &evidence.hit, cancel)?;
        let (parts, _) = self.source_parts(&evidence.hit, source, cancel)?;
        let text = parts
            .iter()
            .find(|(page, _)| *page == evidence.part.page().unwrap_or(0))
            .and_then(|(_, text)| text.get(evidence.part.byte_range()))
            .ok_or(TextIndexError::HitExpired)?
            .to_owned();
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
        let root = evidence.hit.root();
        let locator = EvidenceLocator {
            version: 1,
            space: space.cache_key(),
            authorization,
            root_path: root.path.as_os_str().as_bytes().to_vec(),
            root_identity: root.identity.clone(),
            relative: evidence.hit.relative_path().as_os_str().as_bytes().to_vec(),
            revision: evidence.hit.hit.version_key().to_vec(),
            part: evidence.part.clone(),
        };
        if !locator.is_valid() {
            return Err(TextIndexError::HitExpired);
        }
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
        let evidence = SemanticEvidence {
            hit: TextHit { space, root, hit },
            part: locator.part.clone(),
        };
        let text = self.read_evidence(store, space, &evidence, cancel)?;
        if store.root_authorization(space)?.0 != authorization {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(text)
    }

    pub(crate) fn evidence_for_hit(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        query: &str,
        cancel: &Cancellation,
    ) -> Result<Option<SemanticEvidence>, TextIndexError> {
        let source = self.0.confirm(store, space, hit, cancel)?;
        let (parts, _) = self.source_parts(hit, source, cancel)?;
        let query = super::search_text(query)?;
        let terms = research_terms(&query);
        let mut passages = Vec::new();
        for (page, text) in &parts {
            collect_passages(&mut passages, *page, text, MAX_DOCUMENT_CHUNKS);
        }
        let best = passages
            .into_iter()
            .enumerate()
            .max_by_key(|(index, passage)| {
                let text = passage.text.to_lowercase();
                (
                    terms
                        .iter()
                        .filter(|term| text.contains(term.as_str()))
                        .count(),
                    std::cmp::Reverse(*index),
                )
            });
        Ok(best.map(|(_, passage)| SemanticEvidence {
            hit: hit.clone(),
            part: if passage.page == 0 {
                SemanticPart::Text {
                    byte_range: passage.range,
                }
            } else {
                SemanticPart::Pdf {
                    page: passage.page,
                    byte_range: passage.range,
                }
            },
        }))
    }

    fn source_parts(
        &self,
        hit: &TextHit,
        source: jwm_file_core::PreviewSource,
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
                let cap = TEXT_BODY_INDEX_BYTES - used;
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
        match source.read_text(cancel) {
            Ok(mut preview) => {
                let partial = preview.truncated || preview.text.len() > TEXT_BODY_INDEX_BYTES;
                preview
                    .text
                    .truncate(preview.text.floor_char_boundary(TEXT_BODY_INDEX_BYTES));
                Ok((vec![(0, preview.text)], partial))
            }
            Err(jwm_file_core::PreviewError::NotText) => Ok((Vec::new(), true)),
            Err(jwm_file_core::PreviewError::Cancelled) => Err(TextIndexError::Cancelled),
            Err(_) => Err(TextIndexError::HitExpired),
        }
    }
}

struct Passage<'a> {
    page: u32,
    range: Range<usize>,
    text: &'a str,
}

fn collect_passages<'a>(
    passages: &mut Vec<Passage<'a>>,
    page: u32,
    content: &'a str,
    limit: usize,
) {
    let mut start = 0;
    while start < content.len() && passages.len() < limit {
        let end = content.floor_char_boundary(start + CHUNK_BYTES);
        let chunk = &content[start..end];
        let text = chunk.trim();
        if !text.is_empty() {
            let first = end - chunk.trim_start().len();
            let range = first..first + text.len();
            passages.push(Passage { page, range, text });
        }
        if end == content.len() {
            break;
        }
        start = content.ceil_char_boundary(end - OVERLAP_BYTES);
    }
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
    cancel: &'a Cancellation,
}

#[derive(Default)]
struct Ranked {
    exact: bool,
    score: usize,
    lexical: Option<TextHit>,
    semantic: Option<Candidate>,
}

impl SearchContext<'_> {
    fn fuse(
        &self,
        query: &str,
        mut lexical: Vec<TextHit>,
        semantic: Vec<Candidate>,
        limit: usize,
    ) -> Result<(Vec<TextHit>, Vec<SemanticEvidence>), TextIndexError> {
        let mut ranked = BTreeMap::<DocumentKey, Ranked>::new();
        let terms = research_terms(query);
        // Keep the lexical match exact. Title matches rank ahead of matches
        // from the folded document body before reciprocal-rank fusion.
        lexical.sort_by_cached_key(|hit| {
            let title = hit.title().to_lowercase();
            let title_match = terms.iter().all(|term| title.contains(term));
            (
                !title_match,
                hit.root().path.clone(),
                hit.relative_path().to_path_buf(),
            )
        });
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
                if let Some(hit) = self.hit_at(&key)? {
                    let entry = ranked.entry(key).or_default();
                    entry.exact = true;
                    entry.lexical = Some(hit);
                }
            }
        }
        let mut ranked: Vec<_> = ranked.into_iter().collect();
        ranked.sort_by(|(left_key, left), (right_key, right)| {
            right
                .exact
                .cmp(&left.exact)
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
                None => self.hit_at(&key)?,
            };
            let Some(hit) = hit else {
                continue;
            };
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

    fn hit_at(&self, key: &DocumentKey) -> Result<Option<TextHit>, TextIndexError> {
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
        let catalog: Catalog = self
            .index
            .existing_catalog(&generation.root)?
            .ok_or(TextIndexError::NotIndexed)?;
        Ok(catalog
            .research_hit_at(scope, &key.relative)?
            .map(|hit| TextHit {
                space: self.space,
                root: generation.root.clone(),
                hit,
            }))
    }
}

fn reciprocal_rank(rank: usize) -> usize {
    1_000_000 / (61 + rank)
}
