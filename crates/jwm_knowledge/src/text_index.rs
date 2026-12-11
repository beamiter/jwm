//! Rebuildable text and PDF catalogs for authorized knowledge roots.

mod backlinks;
mod live;
mod query;
mod refresh;
#[cfg(feature = "semantic-index")]
pub mod semantic;
mod service;
mod tag_rank;

use crate::{
    local_source,
    store::{
        ExcerptSearchCursor, ExcerptSearchHit, ExcerptSearchKind, Root, SearchMetadataPredicate,
        SpaceId, Store, StoreError,
    },
};
use jwm_content_index::{
    Hit, Kind, QuestionAfter, QuestionRanking, QuestionRequest, QuestionTokenizer,
    RankedResearchRequest, ResearchRank, Root as IndexRoot, SEARCH_QUERY_MAX_BYTES,
    SEARCH_RESULT_LIMIT, Scan, Scope, Store as Catalog, cjk_question_terms, literal_search_tag,
    research_terms,
};
use jwm_file_core::{Cancellation, DirectoryHandle, PreviewSource};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::VecDeque,
    fmt,
    fs::{self, DirBuilder},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

pub use backlinks::{Backlink, BacklinkContext, BacklinkPage};
pub use jwm_content_index::{MatchField, MatchFields, PdfCoverage, TEXT_BODY_INDEX_BYTES};
pub use live::{LiveIndexUpdate, LiveIndexWatch};
pub use refresh::IndexRefreshOutcome;
pub use service::run_index_service;

#[derive(Debug)]
pub enum TextIndexError {
    State(io::Error),
    Store(StoreError),
    Catalog(Box<dyn std::error::Error + Send + Sync>),
    RootNotAuthorized,
    RootUnavailable,
    NotIndexed,
    HitExpired,
    CursorExpired,
    InvalidPageSize,
    Cancelled,
    QueryTooLong,
    InvalidFilter(&'static str),
}

impl fmt::Display for TextIndexError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => error.fmt(out),
            Self::Store(error) => error.fmt(out),
            Self::Catalog(error) => error.fmt(out),
            Self::RootNotAuthorized => out.write_str("Source root is not authorized in this space"),
            Self::RootUnavailable => {
                out.write_str("The saved source root is unavailable or changed")
            }
            Self::NotIndexed => out.write_str("The source root has no published index"),
            Self::HitExpired => out.write_str("The search result has expired; search again"),
            Self::CursorExpired => {
                out.write_str("The search page has expired; refresh the results")
            }
            Self::InvalidPageSize => write!(
                out,
                "Knowledge search page size must be 1–{SEARCH_RESULT_LIMIT}"
            ),
            Self::Cancelled => out.write_str("Knowledge search was cancelled"),
            Self::QueryTooLong => write!(
                out,
                "Knowledge query exceeds {SEARCH_QUERY_MAX_BYTES} bytes"
            ),
            Self::InvalidFilter(message) => out.write_str(message),
        }
    }
}

impl std::error::Error for TextIndexError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::State(error) => Some(error),
            Self::Store(error) => Some(error),
            Self::Catalog(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<io::Error> for TextIndexError {
    fn from(error: io::Error) -> Self {
        Self::State(error)
    }
}

impl From<StoreError> for TextIndexError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<Box<dyn std::error::Error + Send + Sync>> for TextIndexError {
    fn from(error: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self::Catalog(error)
    }
}

type Result<T> = std::result::Result<T, TextIndexError>;

#[derive(Clone, Debug)]
pub struct TextHit {
    space: SpaceId,
    root: Root,
    hit: Hit,
    rank: ResearchRank,
    fields: MatchFields,
    question_tokenizer: Option<QuestionTokenizer>,
}

impl TextHit {
    fn from_catalog(space: SpaceId, root: Root, hit: Hit) -> Self {
        Self {
            space,
            root,
            hit,
            rank: ResearchRank::Lexical,
            fields: MatchFields::default(),
            question_tokenizer: None,
        }
    }

    pub fn match_fields(&self) -> &MatchFields {
        &self.fields
    }

    /// Tokenization actually used to rank this lexical question hit.
    pub fn question_tokenizer(&self) -> Option<QuestionTokenizer> {
        self.question_tokenizer
    }

    pub fn is_exact_name_match(&self) -> bool {
        matches!(
            self.rank,
            ResearchRank::ExactTitle | ResearchRank::ExactFilename
        )
    }

    pub fn ranks_before_saved_excerpts(&self) -> bool {
        matches!(
            self.rank,
            ResearchRank::ExactTitle | ResearchRank::ExactFilename | ResearchRank::ExactTag
        )
    }

    pub fn kind(&self) -> Kind {
        self.hit.kind
    }

    pub fn pdf_coverage(&self) -> Option<PdfCoverage> {
        self.hit.pdf_coverage()
    }

    /// Whether this text hit's published body is limited to the indexed prefix.
    pub fn text_body_is_truncated(&self) -> Option<bool> {
        matches!(self.kind(), Kind::Note | Kind::Code | Kind::Log).then(|| {
            jwm_content_core::FileVersion::cached_byte_len(&self.hit.version_key())
                > TEXT_BODY_INDEX_BYTES as u64
        })
    }

    pub fn path(&self) -> PathBuf {
        self.hit.path()
    }

    pub fn relative_path(&self) -> &Path {
        self.hit.relative_path()
    }

    pub fn root(&self) -> &Root {
        &self.root
    }

    pub fn title(&self) -> &str {
        &self.hit.title
    }

    pub fn detail(&self) -> &str {
        &self.hit.detail
    }
}

#[derive(Default, Debug)]
pub struct TextSearch {
    pub hits: Vec<TextHit>,
    pub has_more: bool,
    pub unindexed_roots: Vec<Root>,
    pub unavailable_roots: Vec<Root>,
    pub unindexed_tag_roots: Vec<Root>,
    pub unranked_roots: Vec<Root>,
}

/// A bounded batch associated with one search snapshot.
#[derive(Debug)]
pub struct TextSearchPage {
    pub search: TextSearch,
    pub next_cursor: Option<TextSearchCursor>,
}

/// An opaque continuation for the exact query and space submitted with a page.
/// Cloning a cursor allows a worker to retry reading the same batch.
#[derive(Clone, Debug)]
pub struct TextSearchCursor {
    snapshot: Arc<SearchSnapshot>,
    after: Option<PageKey>,
    ranking: Option<Arc<QuestionRanking>>,
}

impl TextSearchCursor {
    /// Return to the first batch of the same snapshot after validating it again.
    pub fn rewind(&self) -> Self {
        Self {
            snapshot: self.snapshot.clone(),
            after: None,
            ranking: self.ranking.clone(),
        }
    }
}

#[derive(Debug)]
struct SearchSnapshot {
    directory: PathBuf,
    space: SpaceId,
    query: String,
    authorization: i64,
    metadata_revision: Option<i64>,
    question: Option<QuestionTokenizer>,
    roots: Vec<RootGeneration>,
}

#[derive(Clone, Debug)]
struct PageKey {
    rank: ResearchRank,
    score: Option<f64>,
    root: PathBuf,
    relative: PathBuf,
}

pub struct TextPageRequest<'a> {
    pub query: &'a str,
    pub cursor: Option<&'a TextSearchCursor>,
    pub limit: usize,
}

#[derive(Debug)]
pub struct PdfPageMatch {
    pub page: u32,
    pub context: String,
}

struct MatchingPdfText {
    page: u32,
    text: String,
    folded_offset: usize,
}

/// Return the free text from a search, without its structured filter values.
pub fn search_text(query: &str) -> Result<Cow<'_, str>> {
    Ok(query::parse(query)?.text)
}

/// Terms used to rank a natural-language question, with search facets removed.
pub fn search_question_terms(query: &str) -> Result<Option<Vec<String>>> {
    let query = query::parse(query)?;
    Ok(question_terms(&query.text))
}

/// Exact quoted spans in the free-text query, with facets removed.
/// None denotes malformed quotes and leaves the query on its literal path.
pub fn search_required_phrases(query: &str) -> Result<Option<Vec<String>>> {
    let query = query::parse(query)?;
    Ok(query::required_phrases(&query.text))
}

#[cfg(feature = "semantic-index")]
pub(crate) fn answer_query(
    question: &str,
    max_bytes: usize,
) -> Result<(Cow<'_, str>, Vec<String>)> {
    let query = query::parse_with_limit(question, max_bytes)?;
    let terms = question_terms(&query.text).unwrap_or_else(|| research_terms(&query.text));
    Ok((query.text, terms))
}

fn question_terms(text: &str) -> Option<Vec<String>> {
    query::question_terms(text).map(|terms| cjk_question_terms(text).unwrap_or(terms))
}

/// Whether editing a saved source record can change these search results.
pub fn uses_saved_search_metadata(query: &str) -> bool {
    query::parse(query).is_ok_and(|query| {
        query.filters_metadata()
            || !query.metadata.tags.is_empty()
            || literal_search_tag(&query.text).is_some()
    })
}

#[derive(Clone, Debug)]
pub struct SavedExcerptCursor {
    query: String,
    inner: ExcerptSearchCursor,
}

#[derive(Debug)]
pub struct SavedExcerptPage {
    pub hits: Vec<ExcerptSearchHit>,
    pub next: Option<SavedExcerptCursor>,
    pub skipped_oversized: usize,
    pub revision: i64,
}

/// Search the space's saved evidence independently of the live source index.
pub fn search_saved_excerpts(
    store: &Store,
    space: SpaceId,
    input: &str,
    after: Option<&SavedExcerptCursor>,
    limit: usize,
    cancel: &Cancellation,
) -> Result<Option<SavedExcerptPage>> {
    if after.is_some_and(|cursor| cursor.query != input) {
        return Err(TextIndexError::CursorExpired);
    }
    let query = query::parse(input)?;
    let terms = research_terms(&query.text);
    if terms.is_empty() {
        return Ok(None);
    }
    let mut page = store
        .search_excerpts(
            space,
            &terms,
            &query.metadata,
            after.map(|cursor| &cursor.inner),
            limit,
            cancel,
        )
        .map_err(|error| match error {
            StoreError::SearchExpired => TextIndexError::CursorExpired,
            error => TextIndexError::Store(error),
        })?;
    if let Some(kind) = query.kind {
        page.hits.retain(|hit| {
            let source = match hit.kind {
                ExcerptSearchKind::Pdf => Kind::Pdf,
                ExcerptSearchKind::Image => Kind::Image,
                ExcerptSearchKind::Media => return false,
                ExcerptSearchKind::Text => Kind::of_research_path(&hit.path).unwrap_or(Kind::Note),
            };
            source == kind
        });
    }
    Ok(Some(SavedExcerptPage {
        hits: page.hits,
        next: page.next.map(|inner| SavedExcerptCursor {
            query: input.to_owned(),
            inner,
        }),
        skipped_oversized: page.skipped_oversized,
        revision: page.revision,
    }))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct RootGeneration {
    root: Root,
    state: RootState,
    database: Option<DatabaseIdentity>,
    scope: Option<Scope>,
}

// Keep only aggregate scoring weights, keyed by the exact catalog witnesses
// and a digest of the terms. Result rows and source grants are always reread.
struct CachedQuestionRanking {
    terms: [u8; 32],
    roots: Vec<RootGeneration>,
    weights: Arc<QuestionRanking>,
}

const QUESTION_RANKING_CACHE_SIZE: usize = 32;
static QUESTION_RANKINGS: Mutex<VecDeque<CachedQuestionRanking>> = Mutex::new(VecDeque::new());

fn question_ranking(
    terms: &[String],
    tokenizer: QuestionTokenizer,
    opened: &[(RootGeneration, Option<Catalog>)],
    cancel: &Cancellation,
) -> Result<Arc<QuestionRanking>> {
    let mut key = Sha256::new();
    key.update([match tokenizer {
        QuestionTokenizer::Trigram => 0,
        QuestionTokenizer::HanBigram => 1,
        QuestionTokenizer::EnglishPorter => 2,
    }]);
    for term in terms {
        key.update((term.len() as u64).to_le_bytes());
        key.update(term.as_bytes());
    }
    let key: [u8; 32] = key.finalize().into();
    let indexed = opened
        .iter()
        .filter(|(root, _)| root.state == RootState::Indexed);
    if let Ok(mut cached) = QUESTION_RANKINGS.lock()
        && let Some(position) = cached.iter().position(|entry| {
            entry.terms == key && entry.roots.iter().eq(indexed.clone().map(|(root, _)| root))
        })
        && let Some(entry) = cached.remove(position)
    {
        let weights = entry.weights.clone();
        cached.push_front(entry);
        return Ok(weights);
    }
    let mut statistics = Vec::new();
    for (generation, catalog) in indexed.clone() {
        check_active(cancel)?;
        let scope = generation
            .scope
            .as_ref()
            .ok_or(TextIndexError::CursorExpired)?;
        let catalog = catalog.as_ref().ok_or(TextIndexError::CursorExpired)?;
        let stats = catalog.question_statistics(scope, terms, tokenizer, cancel);
        check_active(cancel)?;
        statistics.push(stats?.ok_or(TextIndexError::CursorExpired)?);
    }
    let weights = Arc::new(QuestionRanking::from_catalogs(&statistics, terms.len())?);
    if let Ok(mut cached) = QUESTION_RANKINGS.lock() {
        cached.push_front(CachedQuestionRanking {
            terms: key,
            roots: indexed.map(|(root, _)| root.clone()).collect(),
            weights: weights.clone(),
        });
        cached.truncate(QUESTION_RANKING_CACHE_SIZE);
    }
    Ok(weights)
}

/// A published catalog revision in an exact, currently authorized space.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexRevision {
    authorization: i64,
    generation: RootGeneration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RootState {
    Unavailable,
    Unindexed,
    Indexed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DatabaseIdentity {
    directory: FilesystemIdentity,
    file: FilesystemIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FilesystemIdentity {
    device: u64,
    inode: u64,
    created: Option<SystemTime>,
}

impl From<fs::Metadata> for FilesystemIdentity {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            created: metadata.created().ok(),
        }
    }
}

/// Each witnessed root has its own disposable catalog. Its key covers the
/// raw path and recorded identity, including filesystem birth time when available.
pub struct TextIndex(PathBuf);

impl TextIndex {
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
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "No absolute state directory")
            })?;
        Self::at(&state.join("jwm/knowledge-content-index"))
    }

    pub fn at(directory: &Path) -> Result<Self> {
        if !directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected an absolute index directory",
            )
            .into());
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Knowledge index directory must be private",
            )
            .into());
        }
        Ok(Self(directory.to_path_buf()))
    }

    /// Publish Markdown and plain text from an explicitly chosen, attached root.
    /// The catalog includes up to [`TEXT_BODY_INDEX_BYTES`] per document body.
    /// This updates derived state only. Call on a worker.
    pub fn rebuild(
        &self,
        store: &Store,
        space: SpaceId,
        root: &Root,
        cancel: &Cancellation,
    ) -> Result<Scan> {
        self.rebuild_guarded(store, space, root, cancel, || Ok(()))
    }

    fn rebuild_guarded(
        &self,
        store: &Store,
        space: SpaceId,
        root: &Root,
        cancel: &Cancellation,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<Scan> {
        check_active(cancel)?;
        require_attachment(store, space, root)?;
        let (_held, index_root) = observe_root(root)?;
        let mut catalog = Catalog::at(&self.catalog_directory(root))?;
        catalog.enable(&index_root)?;
        let scan = catalog.rebuild_research(&index_root, cancel, || {
            require_attachment(store, space, root)?;
            observe_root(root)?;
            before_publish()?;
            Ok(())
        });
        check_active(cancel)?;
        require_attachment(store, space, root)?;
        observe_root(root)?;
        Ok(scan?)
    }

    /// Search only live, indexed attachments from this space. Root and
    /// relative path use the catalog's raw-byte order. Call on a worker.
    pub fn search(
        &self,
        store: &Store,
        space: SpaceId,
        query: &str,
        cancel: &Cancellation,
    ) -> Result<TextSearch> {
        self.search_expected_roots(store, space, &store.roots(space)?, query, cancel)
    }

    /// Search an exact, previously observed set of space attachments. A caller
    /// coordinating device removal can hold these roots for the whole job.
    pub fn search_expected_roots(
        &self,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        query: &str,
        cancel: &Cancellation,
    ) -> Result<TextSearch> {
        self.search_page_expected_roots(
            store,
            space,
            roots,
            TextPageRequest {
                query,
                cursor: None,
                limit: SEARCH_RESULT_LIMIT,
            },
            cancel,
        )
        .map(|page| page.search)
    }

    /// Continue a space search in raw root and relative-path order. A cursor
    /// expires if its query, root authorization, or any catalog snapshot changed.
    /// Existing displayed results can stay visible while the caller refreshes.
    pub fn search_page(
        &self,
        store: &Store,
        space: SpaceId,
        query: &str,
        cursor: Option<&TextSearchCursor>,
        limit: usize,
        cancel: &Cancellation,
    ) -> Result<TextSearchPage> {
        self.search_page_for(
            store,
            space,
            None,
            TextPageRequest {
                query,
                cursor,
                limit,
            },
            cancel,
        )
    }

    /// Page through the exact root attachments held by the caller's worker job.
    pub fn search_page_expected_roots(
        &self,
        store: &Store,
        space: SpaceId,
        roots: &[Root],
        request: TextPageRequest<'_>,
        cancel: &Cancellation,
    ) -> Result<TextSearchPage> {
        self.search_page_for(store, space, Some(roots), request, cancel)
    }

    fn search_page_for(
        &self,
        store: &Store,
        space: SpaceId,
        expected_roots: Option<&[Root]>,
        TextPageRequest {
            query,
            cursor,
            limit,
        }: TextPageRequest<'_>,
        cancel: &Cancellation,
    ) -> Result<TextSearchPage> {
        if !(1..=SEARCH_RESULT_LIMIT).contains(&limit) {
            return Err(TextIndexError::InvalidPageSize);
        }
        let parsed = query::parse(query)?;
        check_active(cancel)?;
        let (authorization, roots) = store.root_authorization(space)?;
        if expected_roots.is_some_and(|expected| expected != roots) {
            return Err(if cursor.is_some() {
                TextIndexError::CursorExpired
            } else {
                TextIndexError::RootNotAuthorized
            });
        }
        let tags = &parsed.metadata.tags;
        let required_phrases = query::required_phrases(&parsed.text).unwrap_or_default();
        let mut question_terms = query::question_terms(&parsed.text);
        let exact_tag = literal_search_tag(&parsed.text);
        let metadata_revision =
            (parsed.filters_metadata() || !tags.is_empty() || exact_tag.is_some())
                .then(|| store.search_metadata_revision(space))
                .transpose()?;
        let saved_exact_tag = if let Some(tag) = exact_tag.as_deref() {
            Some(tag_rank::SavedTags {
                store,
                space,
                key: tag,
                cancel,
                available: store.exact_search_tag_exists(space, tag)?,
            })
        } else {
            None
        };
        let mut exact_tag_predicate = saved_exact_tag
            .as_ref()
            .filter(|tags| tags.available)
            .map(|tags| {
                store.search_metadata_predicate(
                    space,
                    &crate::store::SearchMetadataFilter {
                        tags: vec![tags.key.to_owned()],
                        ..Default::default()
                    },
                )
            })
            .transpose()?;
        let mut reading_metadata = parsed.metadata.clone();
        reading_metadata.tags.clear();
        let mut predicate = parsed
            .filters_metadata()
            .then(|| store.search_metadata_predicate(space, &reading_metadata))
            .transpose()?;
        let mut tagged_predicate = (!tags.is_empty())
            .then(|| store.search_metadata_predicate(space, &parsed.metadata))
            .transpose()?;
        let snapshot = cursor.map(|cursor| &cursor.snapshot);
        if snapshot.is_some_and(|snapshot| {
            snapshot.directory != self.0
                || snapshot.space != space
                || snapshot.query != query
                || snapshot.authorization != authorization
                || snapshot.metadata_revision != metadata_revision
                || !snapshot.roots.iter().map(|root| &root.root).eq(&roots)
        }) {
            return Err(TextIndexError::CursorExpired);
        }

        let mut opened_roots = Vec::with_capacity(roots.len());
        let mut search = TextSearch::default();
        for (index, root) in roots.iter().enumerate() {
            check_active(cancel)?;
            let (generation, catalog) =
                self.open_root_generation(root, snapshot.map(|snapshot| &snapshot.roots[index]))?;
            match generation.state {
                RootState::Unavailable => search.unavailable_roots.push(root.clone()),
                RootState::Unindexed => search.unindexed_roots.push(root.clone()),
                RootState::Indexed => {}
            }
            opened_roots.push((generation, catalog));
        }

        let mut indexes = Vec::new();
        let rank_names = !parsed.text.trim().is_empty();
        for (generation, catalog) in opened_roots
            .iter()
            .filter(|(generation, _)| generation.state == RootState::Indexed)
        {
            check_active(cancel)?;
            let root = &generation.root;
            let scope = generation
                .scope
                .as_ref()
                .ok_or(TextIndexError::CursorExpired)?;
            let catalog = catalog.as_ref().ok_or(TextIndexError::CursorExpired)?;
            let authored_tags = if (tags.is_empty() && exact_tag.is_none())
                || parsed.kind.is_some_and(|kind| kind != Kind::Note)
            {
                false
            } else {
                let ready = catalog
                    .research_tags_current(scope)?
                    .ok_or(TextIndexError::CursorExpired)?;
                if !ready {
                    search.unindexed_tag_roots.push(root.clone());
                }
                ready
            };
            let (names_ready, exact_name_present) = if rank_names {
                catalog
                    .research_name_presence(scope, &parsed.text)?
                    .ok_or(TextIndexError::CursorExpired)?
            } else {
                (false, false)
            };
            if rank_names && !names_ready {
                search.unranked_roots.push(root.clone());
            }
            indexes.push((
                root,
                scope,
                catalog,
                authored_tags,
                (names_ready, exact_name_present),
            ));
        }
        let result_limit = limit;
        let key = cursor.and_then(|cursor| cursor.after.as_ref());
        if question_terms.is_some() {
            'names: for rank in [ResearchRank::ExactTitle, ResearchRank::ExactFilename] {
                for (root, scope, catalog, authored_tags, (_, exact_name_present)) in &indexes {
                    if !exact_name_present {
                        continue;
                    }
                    let mut after = None;
                    loop {
                        check_active(cancel)?;
                        let page = catalog
                            .search_research_rank_page(
                                scope,
                                RankedResearchRequest {
                                    query: &parsed.text,
                                    kind: parsed.kind,
                                    tags: if *authored_tags { tags } else { &[] },
                                    include_non_markdown: true,
                                    rank,
                                    after_relative: after.as_deref(),
                                    limit: SEARCH_RESULT_LIMIT,
                                },
                            )?
                            .ok_or(TextIndexError::CursorExpired)?;
                        for ranked in &page.hits {
                            if !required_phrases.is_empty()
                                && catalog
                                    .research_hit_at_with_constraints(
                                        scope,
                                        ranked.hit.relative_path(),
                                        &[],
                                        &required_phrases,
                                    )?
                                    .is_none()
                            {
                                continue;
                            }
                            if matches_lexical_facets(
                                root,
                                &ranked.hit,
                                *authored_tags,
                                tags,
                                &mut predicate,
                                &mut tagged_predicate,
                                cancel,
                            )? {
                                question_terms = None;
                                break 'names;
                            }
                        }
                        if !page.has_more {
                            break;
                        }
                        after = Some(
                            page.hits
                                .last()
                                .ok_or(TextIndexError::CursorExpired)?
                                .hit
                                .relative_path()
                                .to_path_buf(),
                        );
                    }
                }
            }
        }
        let cjk =
            if question_terms.is_some() && indexes.iter().all(|(_, _, _, _, (ready, _))| *ready) {
                cjk_question_terms(&parsed.text)
            } else {
                None
            };
        let mut english_ready = true;
        if question_terms.is_some() && cjk.is_none() {
            for (_, _, catalog, _, _) in &indexes {
                check_active(cancel)?;
                if !catalog.english_question_available()? {
                    english_ready = false;
                    break;
                }
            }
        }
        let question = question_terms.as_ref().map(|_| {
            if cjk.is_some() {
                QuestionTokenizer::HanBigram
            } else if !english_ready || cjk_question_terms(&parsed.text).is_some() {
                // Older roots need a refresh before their Han postings are
                // complete, and full catalogs can defer English postings.
                // Preserve their previous literal trigram fallback.
                QuestionTokenizer::Trigram
            } else {
                QuestionTokenizer::EnglishPorter
            }
        });
        if snapshot.is_some_and(|snapshot| snapshot.question != question) {
            return Err(TextIndexError::CursorExpired);
        }
        let keyword = parsed.text.trim();
        let keyword_terms = (question.is_none()
            && keyword.chars().count() >= 3
            && keyword.chars().all(char::is_alphanumeric))
        .then(|| vec![keyword.to_owned()]);
        if question.is_none() {
            'ranks: for rank in [
                ResearchRank::ExactTitle,
                ResearchRank::ExactFilename,
                ResearchRank::ExactTag,
                ResearchRank::ExactPhrase,
                ResearchRank::Lexical,
            ] {
                if rank == ResearchRank::Lexical && keyword_terms.is_some() {
                    break 'ranks;
                }
                if key.is_some_and(|key| rank < key.rank) {
                    continue;
                }
                for (root, scope, catalog, authored_tags, (names_ready, exact_name_present)) in
                    &indexes
                {
                    if (matches!(rank, ResearchRank::ExactTitle | ResearchRank::ExactFilename)
                        && !exact_name_present)
                        || (rank == ResearchRank::ExactTag && exact_tag.is_none())
                        || (rank == ResearchRank::ExactPhrase
                            && (!names_ready || research_terms(&parsed.text).len() < 2))
                    {
                        continue;
                    }
                    check_active(cancel)?;
                    let mut after = if let Some(key) = key.filter(|key| key.rank == rank) {
                        match root
                            .path
                            .as_os_str()
                            .as_bytes()
                            .cmp(key.root.as_os_str().as_bytes())
                        {
                            std::cmp::Ordering::Less => continue,
                            std::cmp::Ordering::Equal => Some(key.relative.clone()),
                            std::cmp::Ordering::Greater => None,
                        }
                    } else {
                        None
                    };
                    let post_filter = predicate.is_some()
                        || tagged_predicate.is_some()
                        || rank == ResearchRank::ExactTag
                        || !required_phrases.is_empty()
                        || (matches!(rank, ResearchRank::ExactPhrase | ResearchRank::Lexical)
                            && exact_tag_predicate.is_some());
                    loop {
                        check_active(cancel)?;
                        let limit = if post_filter {
                            SEARCH_RESULT_LIMIT
                        } else {
                            (result_limit - search.hits.len()).max(1)
                        };
                        let request = RankedResearchRequest {
                            query: &parsed.text,
                            kind: parsed.kind,
                            tags: if *authored_tags { tags } else { &[] },
                            include_non_markdown: true,
                            rank,
                            after_relative: after.as_deref(),
                            limit,
                        };
                        let (matches, next) = if rank == ResearchRank::ExactTag
                            && let Some(saved) = &saved_exact_tag
                        {
                            saved.page(root, scope, catalog, request)?
                        } else {
                            let page = catalog
                                .search_research_rank_page(scope, request)?
                                .ok_or(TextIndexError::CursorExpired)?;
                            let next = if page.has_more {
                                Some(
                                    page.hits
                                        .last()
                                        .ok_or(TextIndexError::CursorExpired)?
                                        .hit
                                        .relative_path()
                                        .to_path_buf(),
                                )
                            } else {
                                None
                            };
                            (page.hits, next)
                        };
                        for ranked in matches {
                            let jwm_content_index::RankedResearchHit { hit, mut fields } = ranked;
                            if !required_phrases.is_empty()
                                && catalog
                                    .research_hit_at_with_constraints(
                                        scope,
                                        hit.relative_path(),
                                        &[],
                                        &required_phrases,
                                    )?
                                    .is_none()
                            {
                                continue;
                            }
                            let saved_tags = !tags.is_empty() && !hit.is_markdown();
                            if !matches_lexical_facets(
                                root,
                                &hit,
                                *authored_tags,
                                tags,
                                &mut predicate,
                                &mut tagged_predicate,
                                cancel,
                            )? {
                                continue;
                            }
                            if matches!(rank, ResearchRank::ExactPhrase | ResearchRank::Lexical)
                                && let Some(predicate) = &mut exact_tag_predicate
                                && let Some(binding) = predicate.matches_path(&hit.path())?
                                && matches_source_binding(
                                    root,
                                    &hit,
                                    &binding.source_identity,
                                    cancel,
                                )?
                            {
                                continue;
                            }
                            if search.hits.len() == result_limit {
                                search.has_more = true;
                                break 'ranks;
                            }
                            if saved_tags {
                                fields.insert(MatchField::Tag);
                            }
                            search.hits.push(TextHit {
                                space,
                                root: (*root).clone(),
                                hit,
                                rank,
                                fields,
                                question_tokenizer: None,
                            });
                        }
                        let Some(next) = next else { break };
                        if !post_filter {
                            search.has_more = true;
                            break 'ranks;
                        }
                        after = Some(next);
                    }
                }
            }
        }

        let mut last_score = None;
        let mut compiled_ranking = cursor.and_then(|cursor| cursor.ranking.clone());
        let scored_terms = cjk.or(question_terms).or(keyword_terms);
        if !search.has_more
            && let Some(terms) = scored_terms
        {
            let tokenizer = question.unwrap_or(QuestionTokenizer::Trigram);
            let limit = result_limit - search.hits.len();
            if compiled_ranking.is_none() && indexes.len() > 1 {
                compiled_ranking =
                    Some(question_ranking(&terms, tokenizer, &opened_roots, cancel)?);
            }
            let mut candidates = Vec::new();
            let mut root_has_more = false;
            let post_filter = predicate.is_some()
                || tagged_predicate.is_some()
                || !tags.is_empty()
                || (question.is_none() && exact_tag_predicate.is_some());
            let key = key.filter(|key| key.rank == ResearchRank::Lexical);
            for (root, scope, catalog, authored_tags, _) in &indexes {
                let mut local_after = None::<(f64, PathBuf)>;
                let mut retained = 0;
                loop {
                    check_active(cancel)?;
                    let after = local_after
                        .as_ref()
                        .map(|(score, path)| QuestionAfter {
                            score: *score,
                            root_order: std::cmp::Ordering::Equal,
                            relative: path,
                        })
                        .or_else(|| {
                            key.map(|key| QuestionAfter {
                                score: key.score.unwrap_or(f64::NAN),
                                root_order: root
                                    .path
                                    .as_os_str()
                                    .as_bytes()
                                    .cmp(key.root.as_os_str().as_bytes()),
                                relative: &key.relative,
                            })
                        });
                    let request = QuestionRequest {
                        terms: &terms,
                        tokenizer,
                        kind: parsed.kind,
                        tags: if *authored_tags { tags } else { &[] },
                        include_non_markdown: true,
                        ranking: compiled_ranking.as_deref(),
                        required_phrases: &required_phrases,
                        after,
                        limit: if post_filter {
                            SEARCH_RESULT_LIMIT
                        } else {
                            limit.max(1)
                        },
                        cancel,
                    };
                    let page = if question.is_some() {
                        catalog.search_research_question_page(scope, request)
                    } else {
                        catalog.search_research_literal_page(scope, request)
                    };
                    check_active(cancel)?;
                    let page = page?.ok_or(TextIndexError::CursorExpired)?;
                    let next = page.hits.last().map(|scored| {
                        (
                            scored.score,
                            scored.ranked.hit.relative_path().to_path_buf(),
                        )
                    });
                    for mut scored in page.hits {
                        let hit = &scored.ranked.hit;
                        let saved_tags = !tags.is_empty() && !hit.is_markdown();
                        if !matches_lexical_facets(
                            root,
                            hit,
                            *authored_tags,
                            tags,
                            &mut predicate,
                            &mut tagged_predicate,
                            cancel,
                        )? {
                            continue;
                        }
                        if question.is_none()
                            && let Some(predicate) = &mut exact_tag_predicate
                            && let Some(binding) = predicate.matches_path(&hit.path())?
                            && matches_source_binding(root, hit, &binding.source_identity, cancel)?
                        {
                            continue;
                        }
                        if saved_tags {
                            scored.ranked.fields.insert(MatchField::Tag);
                        }
                        retained += 1;
                        candidates.push(((*root).clone(), scored));
                        if retained > limit {
                            break;
                        }
                    }
                    if retained > limit {
                        root_has_more = true;
                        break;
                    }
                    if !post_filter {
                        root_has_more |= page.has_more;
                        break;
                    }
                    if !page.has_more {
                        break;
                    }
                    local_after = Some(next.ok_or(TextIndexError::CursorExpired)?);
                }
            }
            candidates.sort_by(|(left_root, left), (right_root, right)| {
                left.score
                    .total_cmp(&right.score)
                    .then_with(|| {
                        left_root
                            .path
                            .as_os_str()
                            .as_bytes()
                            .cmp(right_root.path.as_os_str().as_bytes())
                    })
                    .then_with(|| {
                        left.ranked
                            .hit
                            .relative_path()
                            .as_os_str()
                            .as_bytes()
                            .cmp(right.ranked.hit.relative_path().as_os_str().as_bytes())
                    })
            });
            search.has_more = root_has_more || candidates.len() > limit;
            for (root, scored) in candidates.into_iter().take(limit) {
                last_score = Some(scored.score);
                search.hits.push(TextHit {
                    space,
                    root,
                    hit: scored.ranked.hit,
                    rank: ResearchRank::Lexical,
                    fields: scored.ranked.fields,
                    question_tokenizer: question,
                });
            }
        }

        for (generation, catalog) in &opened_roots {
            check_active(cancel)?;
            let directory = self.catalog_directory(&generation.root);
            let database = database_identity(&directory)?;
            if database != generation.database
                || Self::catalog_generation(
                    &generation.root,
                    &directory,
                    database,
                    catalog.as_ref(),
                )? != *generation
            {
                return Err(TextIndexError::CursorExpired);
            }
        }
        check_active(cancel)?;
        if store.root_authorization(space)? != (authorization, roots) {
            return Err(TextIndexError::CursorExpired);
        }
        if let Some(revision) = metadata_revision
            && store.search_metadata_revision(space)? != revision
        {
            return Err(TextIndexError::CursorExpired);
        }
        let next_cursor = if search.has_more {
            let last = search.hits.last().ok_or(TextIndexError::CursorExpired)?;
            Some(TextSearchCursor {
                snapshot: snapshot.cloned().unwrap_or_else(|| {
                    Arc::new(SearchSnapshot {
                        directory: self.0.clone(),
                        space,
                        query: query.to_owned(),
                        authorization,
                        metadata_revision,
                        question,
                        roots: opened_roots
                            .into_iter()
                            .map(|(generation, _)| generation)
                            .collect(),
                    })
                }),
                after: Some(PageKey {
                    rank: last.rank,
                    score: last_score,
                    root: last.root.path.clone(),
                    relative: last.relative_path().to_path_buf(),
                }),
                ranking: compiled_ranking,
            })
        } else {
            None
        };
        Ok(TextSearchPage {
            search,
            next_cursor,
        })
    }

    fn root_generation(
        &self,
        root: &Root,
        expected: Option<&RootGeneration>,
    ) -> Result<RootGeneration> {
        self.open_root_generation(root, expected)
            .map(|(generation, _)| generation)
    }

    fn open_root_generation(
        &self,
        root: &Root,
        expected: Option<&RootGeneration>,
    ) -> Result<(RootGeneration, Option<Catalog>)> {
        let directory = self.catalog_directory(root);
        let database = database_identity(&directory)?;
        if expected.is_some_and(|expected| expected.database != database) {
            return Err(TextIndexError::CursorExpired);
        }
        let catalog = if database.is_some() {
            Some(Catalog::open_existing(&directory)?.ok_or(TextIndexError::CursorExpired)?)
        } else {
            None
        };
        let generation = Self::catalog_generation(root, &directory, database, catalog.as_ref())?;
        if expected.is_some_and(|expected| *expected != generation) {
            return Err(TextIndexError::CursorExpired);
        }
        Ok((generation, catalog))
    }

    fn catalog_generation(
        root: &Root,
        directory: &Path,
        database: Option<DatabaseIdentity>,
        catalog: Option<&Catalog>,
    ) -> Result<RootGeneration> {
        let live = observe_root(root).ok();
        let scope = catalog
            .map(|catalog| catalog.scope_at(&root.path))
            .transpose()?
            .flatten();
        if database != database_identity(directory)? {
            return Err(TextIndexError::CursorExpired);
        }
        let state = match live {
            None => RootState::Unavailable,
            Some((_held, index_root))
                if scope
                    .as_ref()
                    .is_some_and(|scope| scope.is_indexed() && *scope.root() == index_root) =>
            {
                RootState::Indexed
            }
            Some(_) => RootState::Unindexed,
        };
        Ok(RootGeneration {
            root: root.clone(),
            state,
            database,
            scope,
        })
    }

    /// Observe the published revision for passive refresh notifications.
    /// Readers still verify their own page cursor and source revision.
    pub fn index_revision(
        &self,
        store: &Store,
        space: SpaceId,
        root: &Root,
    ) -> Result<Option<IndexRevision>> {
        let (authorization, roots) = store.root_authorization(space)?;
        if !roots.contains(root) {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let generation = self.root_generation(root, None)?;
        if store.root_authorization(space)? != (authorization, roots) {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(
            (generation.state == RootState::Indexed).then_some(IndexRevision {
                authorization,
                generation,
            }),
        )
    }

    /// Obtain the exact indexed descriptor for a hit that still belongs to
    /// this space. The caller should keep and read the returned descriptor.
    pub fn confirm(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        cancel: &Cancellation,
    ) -> Result<PreviewSource> {
        check_active(cancel)?;
        if hit.space != space {
            return Err(TextIndexError::RootNotAuthorized);
        }
        require_attachment(store, space, &hit.root)?;
        let (_held, index_root) = observe_root(&hit.root)?;
        let catalog = self
            .existing_catalog(&hit.root)?
            .ok_or(TextIndexError::NotIndexed)?;
        if !catalog.indexed(&index_root)? {
            return Err(TextIndexError::NotIndexed);
        }
        let source = catalog.confirm(&hit.hit, cancel);
        check_active(cancel)?;
        let source = source.map_err(|_| TextIndexError::HitExpired)?;
        require_attachment(store, space, &hit.root)?;
        observe_root(&hit.root)?;
        source.verify(cancel).map_err(|error| match error {
            jwm_file_core::PreviewError::Cancelled => TextIndexError::Cancelled,
            _ => TextIndexError::HitExpired,
        })?;
        Ok(source)
    }

    /// Find the best matching physical page of the selected PDF search.
    /// Ordinary keyword searches still require all terms to match one page.
    pub fn matching_pdf_page(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        query: &str,
        cancel: &Cancellation,
    ) -> Result<Option<u32>> {
        Ok(self
            .matching_pdf_text(store, space, hit, query, cancel, 1)?
            .first()
            .map(|page| page.page))
    }

    /// Expand a PDF hit into indexed physical pages, ordered by term coverage
    /// for questions or physical page number for ordinary keyword searches.
    pub fn matching_pdf_pages(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        query: &str,
        cancel: &Cancellation,
    ) -> Result<Vec<PdfPageMatch>> {
        let held = self.confirm(store, space, hit, cancel)?;
        let pages = self.matching_pdf_text(store, space, hit, query, cancel, usize::MAX)?;
        held.verify(cancel).map_err(|error| match error {
            jwm_file_core::PreviewError::Cancelled => TextIndexError::Cancelled,
            _ => TextIndexError::HitExpired,
        })?;
        Ok(pages
            .into_iter()
            .map(|page| PdfPageMatch {
                page: page.page,
                context: crate::store::search_preview(&page.text, page.folded_offset),
            })
            .collect())
    }

    fn matching_pdf_text(
        &self,
        store: &Store,
        space: SpaceId,
        hit: &TextHit,
        query: &str,
        cancel: &Cancellation,
        limit: usize,
    ) -> Result<Vec<MatchingPdfText>> {
        let query = search_text(query)?;
        check_active(cancel)?;
        if hit.space != space {
            return Err(TextIndexError::RootNotAuthorized);
        }
        require_attachment(store, space, &hit.root)?;
        let (_held, _) = observe_root(&hit.root)?;
        let question = hit.question_tokenizer().and_then(|tokenizer| {
            query::question_terms(&query).map(|terms| {
                if tokenizer == QuestionTokenizer::HanBigram {
                    cjk_question_terms(&query).unwrap_or(terms)
                } else {
                    terms
                }
            })
        });
        let is_question = question.is_some();
        let terms = question.unwrap_or_else(|| research_terms(&query));
        let required_phrases = query::required_phrases(&query).unwrap_or_default();
        if hit.kind() != Kind::Pdf || (terms.is_empty() && required_phrases.is_empty()) {
            return Ok(Vec::new());
        }
        let catalog = self
            .existing_catalog(&hit.root)?
            .ok_or(TextIndexError::NotIndexed)?;
        let pages = catalog.indexed_pdf_pages(&hit.hit)?;
        let mut found = Vec::new();
        for page in pages {
            check_active(cancel)?;
            if !required_phrases.is_empty() {
                let folded = page.text.to_lowercase();
                let offsets = required_phrases
                    .iter()
                    .filter_map(|phrase| folded.find(phrase))
                    .collect::<Vec<_>>();
                if let Some(&folded_offset) = offsets.iter().min() {
                    found.push((
                        offsets.len(),
                        MatchingPdfText {
                            page: page.page,
                            text: page.text,
                            folded_offset,
                        },
                    ));
                }
                continue;
            }
            if is_question && hit.question_tokenizer() == Some(QuestionTokenizer::EnglishPorter) {
                let evidence =
                    jwm_content_index::english_question_evidence(&page.text, &terms, cancel);
                check_active(cancel)?;
                let evidence = evidence.map_err(TextIndexError::Catalog)?;
                let Some(first) = evidence.first() else {
                    continue;
                };
                let folded_offset = page.text[..first.range.start].to_lowercase().len();
                let mut matched = evidence.iter().map(|item| item.term).collect::<Vec<_>>();
                matched.sort_unstable();
                matched.dedup();
                found.push((
                    matched.len(),
                    MatchingPdfText {
                        page: page.page,
                        text: page.text,
                        folded_offset,
                    },
                ));
                continue;
            }
            let folded = page.text.to_lowercase();
            let mut offsets = terms.iter().filter_map(|term| folded.find(term));
            if let Some(folded_offset) = offsets.next() {
                let count = offsets.count() + 1;
                if is_question || count == terms.len() {
                    found.push((
                        count,
                        MatchingPdfText {
                            page: page.page,
                            text: page.text,
                            folded_offset,
                        },
                    ));
                }
                if !is_question && found.len() == limit {
                    break;
                }
            }
        }
        if is_question || !required_phrases.is_empty() {
            found.sort_by_key(|(count, page)| (std::cmp::Reverse(*count), page.page));
        }
        require_attachment(store, space, &hit.root)?;
        observe_root(&hit.root)?;
        check_active(cancel)?;
        Ok(found
            .into_iter()
            .take(limit)
            .map(|(_, page)| page)
            .collect())
    }

    fn catalog_directory(&self, root: &Root) -> PathBuf {
        let mut hash = Sha256::new();
        hash.update(root.path.as_os_str().as_bytes());
        hash.update(root.identity.as_slice());
        let encoded: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        self.0.join(encoded)
    }

    fn existing_catalog(&self, root: &Root) -> Result<Option<Catalog>> {
        Ok(Catalog::open_existing(&self.catalog_directory(root))?)
    }
}

fn database_identity(directory: &Path) -> Result<Option<DatabaseIdentity>> {
    match fs::symlink_metadata(directory.join("content.sqlite")) {
        Ok(file) => match fs::symlink_metadata(directory) {
            Ok(directory) => Ok(Some(DatabaseIdentity {
                directory: directory.into(),
                file: file.into(),
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        },
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn check_active(cancel: &Cancellation) -> Result<()> {
    cancel.check().map_err(|_| TextIndexError::Cancelled)
}

fn matches_lexical_facets<'a>(
    root: &Root,
    hit: &Hit,
    authored_tags: bool,
    tags: &[String],
    reading: &mut Option<SearchMetadataPredicate<'a>>,
    tagged: &mut Option<SearchMetadataPredicate<'a>>,
    cancel: &Cancellation,
) -> Result<bool> {
    let saved_tags = !tags.is_empty() && !hit.is_markdown();
    if !tags.is_empty() && !saved_tags && !authored_tags {
        return Ok(false);
    }
    let predicate = if saved_tags { tagged } else { reading };
    let Some(predicate) = predicate else {
        return Ok(true);
    };
    check_active(cancel)?;
    let Some(binding) = predicate.matches_path(&hit.path())? else {
        return Ok(false);
    };
    matches_source_binding(root, hit, &binding.source_identity, cancel)
}

fn matches_source_binding(
    root: &Root,
    hit: &Hit,
    binding: &[u8],
    cancel: &Cancellation,
) -> Result<bool> {
    let Some((identity_key, fingerprint)) = local_source::split_source_key(binding) else {
        return Ok(false);
    };
    let expected =
        local_source::root_identity(&root.path).map_err(|_| TextIndexError::CursorExpired)?;
    if expected.key_bytes() != root.identity.as_slice() {
        return Err(TextIndexError::CursorExpired);
    }
    let pinned = local_source::pin(
        &root.path,
        expected,
        hit.relative_path(),
        Some(local_source::Binding::Saved {
            identity_key,
            version_key: fingerprint.map(|key| &key[..local_source::METADATA_BYTES]),
        }),
        usize::MAX,
        cancel,
    );
    let file = match pinned {
        Ok(file) => file,
        Err(local_source::LocalSourceError::Cancelled) => return Err(TextIndexError::Cancelled),
        Err(_) => return Ok(false),
    };
    if file.version().cache_key_bytes() != hit.version_key() {
        return Ok(false);
    }
    if let Some(fingerprint) = fingerprint {
        let mut input = file.clone_input()?.take(file.version().byte_len());
        let mut bytes = [0; 64 * 1024];
        let mut digest = Sha256::new();
        while input.limit() != 0 {
            check_active(cancel)?;
            let count = input.read(&mut bytes)?;
            if count == 0 {
                return Ok(false);
            }
            digest.update(&bytes[..count]);
        }
        if digest.finalize().as_slice() != &fingerprint[local_source::METADATA_BYTES..] {
            return Ok(false);
        }
    }
    let verified = file.verify(cancel).is_ok();
    check_active(cancel)?;
    Ok(verified)
}

fn require_attachment(store: &Store, space: SpaceId, root: &Root) -> Result<()> {
    if !store.roots(space)?.contains(root) {
        return Err(TextIndexError::RootNotAuthorized);
    }
    Ok(())
}

fn observe_root(root: &Root) -> Result<(DirectoryHandle, IndexRoot)> {
    // Keep the observed inode alive while the catalog validates the path.
    let held = DirectoryHandle::open(&root.path).map_err(|_| TextIndexError::RootUnavailable)?;
    let identity =
        local_source::root_identity(&root.path).map_err(|_| TextIndexError::RootUnavailable)?;
    if identity.key_bytes() != root.identity.as_slice()
        || identity.file_identity() != held.identity()
    {
        return Err(TextIndexError::RootUnavailable);
    }
    let index_root = IndexRoot {
        path: root.path.clone(),
        identity: held.identity(),
    };
    Ok((held, index_root))
}

// Test fixtures share the process-wide content-index worker budget.
#[cfg(test)]
pub(crate) static INDEX_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        markdown,
        text_workspace::{CaptureSelection, attach_root, capture_selection, register_text},
    };
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-text-index-{}", markdown::new_id().unwrap()));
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
    fn ranked_pages_prioritize_title_then_filename_across_distinct_authorized_roots() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let first = fixture.0.join("a");
        let second = fixture.0.join("b");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let title = second.join("paper.md");
        let name = first.join("Contact constraint.md");
        let body = first.join("a-encounter.md");
        fs::write(&title, "# Contact constraint\n\nAbout events").unwrap();
        fs::write(&name, "# Early notes\n\nLab setup").unwrap();
        fs::write(&body, "# Experiment\n\nThe contact constraint changed").unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Research").unwrap();
        attach_root(&mut store, space, &first).unwrap();
        attach_root(&mut store, space, &second).unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        for root in store.roots(space).unwrap() {
            index.rebuild(&store, space, &root, &cancel).unwrap();
        }
        let query = "type:note \"contact constraint\"";
        let mut cursor = None;
        for (path, field) in [
            (title, MatchField::Title),
            (name, MatchField::Filename),
            (body, MatchField::Body),
        ] {
            let page = index
                .search_page(&store, space, query, cursor.as_ref(), 1, &cancel)
                .unwrap();
            let [hit] = page.search.hits.as_slice() else {
                panic!("expected a ranked hit");
            };
            assert_eq!(hit.path(), path);
            assert!(hit.match_fields().contains(field));
            cursor = page.next_cursor;
        }
        assert!(cursor.is_none());
    }

    #[test]
    fn exact_phrases_rank_before_scattered_terms_with_stable_cross_root_pages() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let first = fixture.0.join("a");
        let second = fixture.0.join("b");
        fs::create_dir(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let phrase = "pointer-only plus static lossless";
        let title = first.join("zz-title.md");
        let filename = first.join(format!("{phrase}.md"));
        let first_phrase = first.join("m-phrase.md");
        let deep_phrase = first.join("z-phrase.md");
        let other_phrase = second.join("a-phrase.md");
        let scattered = first.join("00-scattered.md");
        let other_scattered = second.join("z-scattered.md");
        fs::write(&title, format!("# {phrase}\n")).unwrap();
        fs::write(&filename, "# Named source\n").unwrap();
        for path in [&first_phrase, &other_phrase] {
            fs::write(path, format!("# Report\n\nExplicit {phrase} mode\n")).unwrap();
        }
        fs::write(
            &deep_phrase,
            format!(
                "# Engineering report\n{}\n### Explicit {phrase} mode\n",
                "earlier observations\n".repeat(9_000)
            ),
        )
        .unwrap();
        for path in [&scattered, &other_scattered] {
            fs::write(
                path,
                "# Overview\npointer-only with PNG plus baseline\nstatic experimental lossless\n",
            )
            .unwrap();
        }
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Phrase ranking").unwrap();
        attach_root(&mut store, space, &first).unwrap();
        attach_root(&mut store, space, &second).unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        for root in store.roots(space).unwrap() {
            index.rebuild(&store, space, &root, &cancel).unwrap();
        }
        let expected = vec![
            title,
            filename,
            first_phrase.clone(),
            deep_phrase.clone(),
            other_phrase.clone(),
            scattered,
            other_scattered,
        ];
        for page_size in [1, 2, 3] {
            let mut cursor = None;
            let mut paths = Vec::new();
            loop {
                let page = index
                    .search_page(&store, space, phrase, cursor.as_ref(), page_size, &cancel)
                    .unwrap();
                for hit in &page.search.hits {
                    assert_eq!(
                        hit.ranks_before_saved_excerpts(),
                        matches!(
                            hit.rank,
                            ResearchRank::ExactTitle | ResearchRank::ExactFilename
                        ),
                        "ordinary phrase matches follow saved evidence"
                    );
                }
                paths.extend(page.search.hits.iter().map(TextHit::path));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
                assert!(paths.len() < expected.len());
            }
            assert_eq!(
                paths, expected,
                "all tiers preserve disjoint cursor boundaries"
            );
        }
        let quoted = index
            .search_page(&store, space, &format!("\"{phrase}\""), None, 10, &cancel)
            .unwrap();
        assert_eq!(
            quoted
                .search
                .hits
                .iter()
                .map(TextHit::path)
                .collect::<Vec<_>>(),
            expected[..5]
        );
    }

    #[test]
    fn prose_source_names_keep_precedence_and_respect_scoped_exclusion() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        let query = "Overview of Project Results";
        let title = Path::new("z-title.md");
        let filename = Path::new("Overview of Project Results.md");
        let repeated = Path::new("a-repeated.md");
        let partial = Path::new("member.md");
        fs::write(source.join(title), format!("# {query}\nA brief index.\n")).unwrap();
        fs::write(
            source.join(filename),
            "# Filename reference\nA short description.\n",
        )
        .unwrap();
        fs::write(
            source.join(repeated),
            format!("# Repeated body\n{}", format!("{query}\n").repeat(80)),
        )
        .unwrap();
        fs::write(source.join(partial),"<!-- jwm-tags: Selected -->\n# Selected evidence\nThe overview explains the results recorded today.\n").unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Exact prose names").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let group = store.create_collection(space, "Evidence").unwrap();
        let member = register_text(&mut store, space, &source, partial, &cancel).unwrap();
        store
            .set_membership(space, group, member.document_id(), true)
            .unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let expected = vec![title, filename, repeated];
        let mut found = Vec::new();
        let mut cursor = None;
        loop {
            let page = index
                .search_page(&store, space, query, cursor.as_ref(), 1, &cancel)
                .unwrap();
            found.extend(
                page.search
                    .hits
                    .iter()
                    .map(|hit| hit.relative_path().to_path_buf()),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
            assert!(found.len() < expected.len());
        }
        assert_eq!(found, expected);
        for scoped in [
            format!("collection:Evidence {query}"),
            format!("tag:Selected {query}"),
        ] {
            let page = index
                .search_page(&store, space, &scoped, None, 1, &cancel)
                .unwrap();
            assert_eq!(
                page.search.hits[0].relative_path(),
                partial,
                "excluded exact names cannot force strict matching inside the chosen scope"
            );
            assert!(page.next_cursor.is_none());
        }
    }

    #[test]
    fn quoted_prose_requires_all_literal_spans_before_scored_pagination() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Quoted questions").unwrap();
        let collection = store.create_collection(space, "Reviewed Reports").unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let query = r#"Where were "running experiments" studied in the "polar zone"?"#;
        let mut expected = Vec::new();
        for name in ["one", "two"] {
            let source = fixture.0.join(name);
            fs::create_dir(&source).unwrap();
            attach_root(&mut store, space, &source).unwrap();
            for number in 0..2 {
                let relative = PathBuf::from(format!("good-{number}.md"));
                fs::write(source.join(&relative),"<!-- jwm-tags: Selected -->\n# Results\nRunning experiments in the polar zone were studied carefully.\n").unwrap();
                let document =
                    register_text(&mut store, space, &source, &relative, &cancel).unwrap();
                store
                    .set_membership(space, collection, document.document_id(), true)
                    .unwrap();
                expected.push(source.join(relative));
            }
            for number in 0..SEARCH_RESULT_LIMIT + 2 {
                fs::write(source.join(format!("a-no-quote-{number}.md")),
                    "# Polar studies\nThe running experimental work in polar regions was studied repeatedly.\n").unwrap();
            }
            fs::write(
                source.join("singular.md"),
                "Running experiment in the polar zone.\n",
            )
            .unwrap();
            fs::write(
                source.join("reversed.md"),
                "Experiments running in the polar zone.\n",
            )
            .unwrap();
            fs::write(
                source.join("newline.md"),
                "Running\nexperiments in the polar zone.\n",
            )
            .unwrap();
            fs::write(
                source.join("warm.md"),
                "Running experiments in a warm region.\n",
            )
            .unwrap();
        }
        let roots = store.roots(space).unwrap();
        for root in &roots {
            index.rebuild(&store, space, root, &cancel).unwrap();
        }
        let all = index.search(&store, space, query, &cancel).unwrap();
        assert_eq!(
            all.hits.iter().map(TextHit::path).collect::<Vec<_>>(),
            expected
        );
        assert!(
            all.hits
                .iter()
                .all(|hit| hit.question_tokenizer() == Some(QuestionTokenizer::EnglishPorter))
        );
        for page_size in [1, 2, 3] {
            let mut cursor = None;
            let mut paths = Vec::new();
            loop {
                let page = index
                    .search_page(&store, space, query, cursor.as_ref(), page_size, &cancel)
                    .unwrap();
                paths.extend(page.search.hits.iter().map(TextHit::path));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
                assert!(paths.len() < expected.len());
            }
            assert_eq!(paths, expected);
        }
        let scoped = format!("collection:\"Reviewed Reports\" tag:Selected {query}");
        let first = index
            .search_page(&store, space, &scoped, None, 1, &cancel)
            .unwrap();
        let cursor = first.next_cursor.unwrap();
        assert_eq!(first.search.hits[0].path(), expected[0]);
        let changed_query = scoped.replace("running experiments", "running experiment");
        assert!(matches!(
            index.search_page(&store, space, &changed_query, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
        let literal = index
            .search(
                &store,
                space,
                r#""running experiments" "polar zone""#,
                &cancel,
            )
            .unwrap();
        assert_eq!(literal.hits.len(), 4);
        assert!(
            literal
                .hits
                .iter()
                .all(|hit| hit.question_tokenizer().is_none())
        );
        let held_scope = index
            .existing_catalog(&roots[0])
            .unwrap()
            .unwrap()
            .scope_at(&roots[0].path)
            .unwrap()
            .unwrap();
        let catalog = index.existing_catalog(&roots[0]).unwrap().unwrap();
        assert!(
            catalog
                .research_hit_at_with_constraints(
                    &held_scope,
                    Path::new("singular.md"),
                    &[],
                    &["running experiments".into()]
                )
                .unwrap()
                .is_none()
        );
        assert!(
            catalog
                .research_hit_at_with_constraints(
                    &held_scope,
                    Path::new("good-0.md"),
                    &["selected".into()],
                    &["running experiments".into(), "polar zone".into()]
                )
                .unwrap()
                .is_some()
        );
        store.revoke_root(space, &roots[1].path).unwrap();
        assert!(matches!(
            index.search_page(&store, space, &scoped, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
    }

    #[test]
    fn natural_questions_rank_evidence_and_keep_multi_root_score_cursors() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Question evidence").unwrap();
        let cancel = Cancellation::default();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let question = "How does the journal recover acknowledged transactions after an outage?";
        for root_name in ["one", "two"] {
            let source = fixture.0.join(root_name);
            fs::create_dir(&source).unwrap();
            for number in 0..4 {
                fs::write(source.join(format!("evidence-{number}.md")),
                    "# Recovery record\nThe journal replays committed transactions after an outage.\n").unwrap();
            }
            fs::write(source.join("zz-detailed.md"),
                "# Journal recovery\nThe journal records committed transactions. Recover transactions from the journal after an outage.\n").unwrap();
            fs::write(
                source.join("noise.md"),
                "# unrelated\nA different rendering problem.\n",
            )
            .unwrap();
            attach_root(&mut store, space, &source).unwrap();
        }
        let roots = store.roots(space).unwrap();
        for root in &roots {
            index.rebuild(&store, space, root, &cancel).unwrap();
        }
        let all = index
            .search_page(&store, space, question, None, 20, &cancel)
            .unwrap();
        let expected = all
            .search
            .hits
            .iter()
            .map(TextHit::path)
            .collect::<Vec<_>>();
        assert_eq!(expected.len(), 10);
        assert!(
            expected[..2]
                .iter()
                .all(|path| path.file_name().unwrap() == "zz-detailed.md"),
            "strong evidence ranks before equal-score incidental matches across roots"
        );
        assert!(all.next_cursor.is_none());
        assert!(
            all.search
                .hits
                .iter()
                .all(|hit| hit.match_fields().contains(MatchField::Body))
        );
        for size in [1, 2, 3] {
            let mut after = None;
            let mut paths = Vec::new();
            loop {
                let page = index
                    .search_page(&store, space, question, after.as_ref(), size, &cancel)
                    .unwrap();
                paths.extend(page.search.hits.iter().map(TextHit::path));
                after = page.next_cursor;
                if after.is_none() {
                    break;
                }
                assert!(paths.len() < expected.len());
            }
            assert_eq!(
                paths, expected,
                "equal-score root and path ties stay exclusive"
            );
        }
        assert!(
            index
                .search(
                    &store,
                    space,
                    "journal acknowledged transactions outage",
                    &cancel
                )
                .unwrap()
                .hits
                .is_empty(),
            "ordinary keywords retain their strict complete-term matching"
        );
        assert!(
            index
                .search(&store, space, "\"How does the journal\"", &cancel)
                .unwrap()
                .hits
                .is_empty(),
            "quoted prose remains a literal phrase"
        );
        let first = index
            .search_page(&store, space, question, None, 2, &cancel)
            .unwrap();
        let cursor = first.next_cursor.unwrap();
        assert_eq!(
            index
                .search_page(&store, space, question, Some(&cursor.rewind()), 2, &cancel)
                .unwrap()
                .search
                .hits
                .iter()
                .map(TextHit::path)
                .collect::<Vec<_>>(),
            expected[..2]
        );
        fs::write(
            roots[0].path.join("new.md"),
            "# new\nThe journal explains an outage.\n",
        )
        .unwrap();
        index.rebuild(&store, space, &roots[0], &cancel).unwrap();
        assert!(matches!(
            index.search_page(&store, space, question, Some(&cursor), 2, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
        let page = index
            .search_page(&store, space, question, None, 1, &cancel)
            .unwrap();
        store.revoke_root(space, &roots[1].path).unwrap();
        assert!(matches!(
            index.search_page(
                &store,
                space,
                question,
                page.next_cursor.as_ref(),
                1,
                &cancel
            ),
            Err(TextIndexError::CursorExpired)
        ));
    }

    #[test]
    fn literal_keyword_relevance_follows_exact_ranks_across_pages_and_roots() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Keyword evidence").unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let first_root = fixture.0.join("a");
        let second_root = fixture.0.join("z");
        for root in [&first_root, &second_root] {
            fs::create_dir(root).unwrap();
            attach_root(&mut store, space, root).unwrap();
            fs::write(
                root.join("tied.md"),
                "# Journal\nLonger entry with one kernel mention.\n",
            )
            .unwrap();
        }
        for (root, name, body) in [
            (&first_root, "a-title.md", "# Kernel\nOverview.\n"),
            (&second_root, "b-title.md", "# Kernel\nObservations.\n"),
            (&first_root, "kernel.md", "# Notes\nOverview.\n"),
            (
                &first_root,
                "a-tag.md",
                "<!-- jwm-tags: kernel -->\n\n# Tagged note\nKernel notes.\n",
            ),
            (
                &second_root,
                "z-body.md",
                "# Test results\nKernel kernel kernel kernel kernel.\n",
            ),
        ] {
            fs::write(root.join(name), body).unwrap();
        }
        for root in store.roots(space).unwrap() {
            index.rebuild(&store, space, &root, &cancel).unwrap();
        }

        let expected: Vec<_> = [
            (&first_root, "a-title.md"),
            (&second_root, "b-title.md"),
            (&first_root, "kernel.md"),
            (&first_root, "a-tag.md"),
            (&second_root, "z-body.md"),
            (&first_root, "tied.md"),
            (&second_root, "tied.md"),
        ]
        .into_iter()
        .map(|(root, path)| root.join(path))
        .collect();
        let unpaged = index.search(&store, space, "Kernel", &cancel).unwrap();
        assert_eq!(
            unpaged.hits.iter().map(TextHit::path).collect::<Vec<_>>(),
            expected
        );

        let mut cursor = None;
        for (position, path) in expected.iter().enumerate() {
            let page = index
                .search_page(&store, space, "Kernel", cursor.as_ref(), 1, &cancel)
                .unwrap();
            let [hit] = page.search.hits.as_slice() else {
                panic!("expected one keyword hit on page {position}");
            };
            assert_eq!(&hit.path(), path);
            assert!(hit.question_tokenizer().is_none());
            assert_eq!(page.next_cursor.is_some(), position + 1 < expected.len());
            cursor = page.next_cursor;
        }
    }

    #[test]
    fn question_scores_match_an_unsplit_corpus_with_unequal_sources() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let split = store.create_space("Independent catalogs").unwrap();
        let merged = store.create_space("One catalog").unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let combined = fixture.0.join("combined");
        fs::create_dir(&combined).unwrap();
        let cancel = Cancellation::default();
        for (name, documents) in [
            (
                "one",
                vec![(
                    "answer.md".to_owned(),
                    "Cooling pipes absorb battery heat and reduce temperature.",
                )],
            ),
            (
                "many",
                std::iter::once((
                    "incidental.md".to_owned(),
                    "Cooling equipment was installed. Cooling check passed. Cooling active.",
                ))
                .chain((0..30).map(|id| {
                    (
                        format!("other-{id}.md"),
                        "Deployment notices describe file formats.",
                    )
                }))
                .collect(),
            ),
            (
                "no-matches",
                vec![(
                    "archive.md".to_owned(),
                    "A manuscript about archival source control and unrelated software systems.",
                )],
            ),
        ] {
            let directory = fixture.0.join(name);
            fs::create_dir(&directory).unwrap();
            attach_root(&mut store, split, &directory).unwrap();
            for (file, body) in documents {
                fs::write(directory.join(&file), body).unwrap();
                fs::write(combined.join(file), body).unwrap();
            }
        }
        attach_root(&mut store, merged, &combined).unwrap();
        for space in [split, merged] {
            for root in store.roots(space).unwrap() {
                index.rebuild(&store, space, &root, &cancel).unwrap();
            }
        }
        let question = "How do cooling pipes reduce battery temperature?";
        let combined = index.search(&store, merged, question, &cancel).unwrap();
        let expected: Vec<_> = combined.hits.iter().map(TextHit::relative_path).collect();
        assert_eq!(
            expected,
            [Path::new("answer.md"), Path::new("incidental.md")]
        );
        let first = index
            .search_page(&store, split, question, None, 1, &cancel)
            .unwrap();
        let second = index
            .search_page(
                &store,
                split,
                question,
                first.next_cursor.as_ref(),
                1,
                &cancel,
            )
            .unwrap();
        let actual: Vec<_> = first
            .search
            .hits
            .iter()
            .chain(&second.search.hits)
            .map(TextHit::relative_path)
            .collect();
        assert_eq!(actual, expected);
        assert!(second.next_cursor.is_none());

        let cursor = first.next_cursor.unwrap();
        let original_weights = cursor.ranking.as_ref().unwrap();
        let repeat = index
            .search_page(&store, split, question, None, 1, &cancel)
            .unwrap();
        let repeat_cursor = repeat.next_cursor.unwrap();
        let repeated_weights = repeat_cursor.ranking.as_ref().unwrap();
        assert!(Arc::ptr_eq(original_weights, repeated_weights));

        let roots = store.roots(split).unwrap();
        let archive = roots
            .iter()
            .find(|root| root.path.ends_with("no-matches"))
            .unwrap();
        fs::write(
            archive.path.join("archive.md"),
            "More archival pages were cataloged.",
        )
        .unwrap();
        index.rebuild(&store, split, archive, &cancel).unwrap();
        assert!(matches!(
            index.search_page(&store, split, question, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
        let fresh = index
            .search_page(&store, split, question, None, 1, &cancel)
            .unwrap();
        let fresh_cursor = fresh.next_cursor.unwrap();
        let fresh_weights = fresh_cursor.ranking.as_ref().unwrap();
        assert!(!Arc::ptr_eq(original_weights, fresh_weights));
    }

    #[test]
    fn english_stems_report_real_body_words_and_keep_literal_searches() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        let original = "# Mechanics\nA study measured oscillating structures.\n";
        fs::write(source.join("body.md"), original).unwrap();
        fs::write(
            source.join("oscillating-record.md"),
            "# Record\nOnly a spring and ringside item.\n",
        )
        .unwrap();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Stem evidence").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let cancel = Cancellation::default();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let question = "How were oscillations studied?";
        let result = index.search(&store, space, question, &cancel).unwrap();
        assert_eq!(result.hits.len(), 2);
        let body = result
            .hits
            .iter()
            .find(|hit| hit.relative_path() == Path::new("body.md"))
            .unwrap();
        assert_eq!(
            body.question_tokenizer(),
            Some(QuestionTokenizer::EnglishPorter)
        );
        assert!(body.match_fields().contains(MatchField::Body));
        let terms = search_question_terms(question).unwrap().unwrap();
        let ranges =
            jwm_content_index::english_question_matches(original, &terms, &cancel).unwrap();
        assert_eq!(
            ranges
                .into_iter()
                .map(|range| &original[range])
                .collect::<Vec<_>>(),
            ["study", "oscillating"]
        );
        let metadata = result
            .hits
            .iter()
            .find(|hit| hit.relative_path() == Path::new("oscillating-record.md"))
            .unwrap();
        assert!(metadata.match_fields().contains(MatchField::Filename));
        assert!(!metadata.match_fields().contains(MatchField::Body));
        assert!(!metadata.match_fields().contains(MatchField::Detail));
        assert!(
            index
                .search(&store, space, "studied", &cancel)
                .unwrap()
                .hits
                .is_empty()
        );
        let literal = index.search(&store, space, "study", &cancel).unwrap();
        assert_eq!(literal.hits[0].question_tokenizer(), None);
        let sqlite =
            rusqlite::Connection::open(index.catalog_directory(&root).join("content.sqlite"))
                .unwrap();
        sqlite
            .execute_batch(
                "DROP TRIGGER docs_question_en_insert;
            DROP TRIGGER docs_question_en_delete; DROP TRIGGER docs_question_en_update;
            DROP TABLE question_en;",
            )
            .unwrap();
        drop(sqlite);
        let fallback = index
            .search(&store, space, "How can the study be understood?", &cancel)
            .unwrap();
        assert_eq!(
            fallback.hits[0].question_tokenizer(),
            Some(QuestionTokenizer::Trigram)
        );
        assert!(
            index
                .search(&store, space, question, &cancel)
                .unwrap()
                .hits
                .is_empty(),
            "deferred postings retain the prior literal question behavior"
        );
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let restored = index.search(&store, space, question, &cancel).unwrap();
        assert_eq!(restored.hits.len(), 2);
        assert!(
            restored
                .hits
                .iter()
                .all(|hit| hit.question_tokenizer() == Some(QuestionTokenizer::EnglishPorter))
        );
    }

    #[test]
    #[ignore = "requires installed Poppler PDF tools"]
    fn english_stem_pdf_hits_choose_the_verified_physical_page() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("paper.pdf"),
            include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
        )
        .unwrap();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Stem PDF evidence").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let cancel = Cancellation::default();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let query = "Where are rotating evidences discussed?";
        let search = index.search(&store, space, query, &cancel).unwrap();
        let [hit] = search.hits.as_slice() else {
            panic!("expected the stem-matched PDF");
        };
        assert_eq!(
            hit.question_tokenizer(),
            Some(QuestionTokenizer::EnglishPorter)
        );
        assert_eq!(
            index
                .matching_pdf_page(&store, space, hit, query, &cancel)
                .unwrap(),
            Some(2)
        );
        let pages = index
            .matching_pdf_pages(&store, space, hit, query, &cancel)
            .unwrap();
        assert_eq!(
            pages.iter().map(|page| page.page).collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(pages[0].context, "Rotated evidence");
        let literal = index
            .matching_pdf_pages(&store, space, hit, "\"Rotated evidence\"", &cancel)
            .unwrap();
        assert_eq!(
            literal.iter().map(|page| page.page).collect::<Vec<_>>(),
            [2]
        );
        let mut semantic_only = hit.clone();
        semantic_only.question_tokenizer = None;
        let anchored = r#"Where were first page notes recorded with "Rotated evidence"?"#;
        assert_eq!(
            index
                .matching_pdf_page(&store, space, &semantic_only, anchored, &cancel)
                .unwrap(),
            Some(2)
        );
        let split_quotes = r#"Where are "Rotated evidence" and "Notes & exact evidence" recorded?"#;
        let quoted_pages = index
            .matching_pdf_pages(&store, space, &semantic_only, split_quotes, &cancel)
            .unwrap();
        assert_eq!(
            quoted_pages
                .iter()
                .map(|page| page.page)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(quoted_pages[0].context.contains("Notes & exact evidence"));
        assert!(
            index
                .matching_pdf_page(
                    &store,
                    space,
                    &semantic_only,
                    r#"What uses "Rotated evidence?""#,
                    &cancel
                )
                .unwrap()
                .is_none()
        );
        fs::write(source.join("paper.pdf"), b"changed PDF").unwrap();
        assert!(matches!(
            index.matching_pdf_pages(&store, space, hit, query, &cancel),
            Err(TextIndexError::HitExpired)
        ));
    }

    #[test]
    fn han_questions_recover_bigrams_and_latin_identifiers_across_catalogs() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Mixed-language workspace").unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let han = fixture.0.join("zh");
        let latin = fixture.0.join("en");
        for path in [&han, &latin] {
            fs::create_dir(path).unwrap();
            attach_root(&mut store, space, path).unwrap();
        }
        fs::write(
            han.join("device.md"),
            "甲乙报警需要复位；启动时检查信号。\n",
        )
        .unwrap();
        fs::write(
            latin.join("service.md"),
            "The T800 service comes online after commissioning.\n",
        )
        .unwrap();
        let roots = store.roots(space).unwrap();
        let han_root = roots.iter().find(|root| root.path == han).unwrap();
        for root in &roots {
            index.rebuild(&store, space, root, &cancel).unwrap();
        }
        let question = "如何排查甲乙故障？";
        let find = |question| index.search(&store, space, question, &cancel).unwrap().hits;
        assert_eq!(find(question)[0].relative_path(), Path::new("device.md"));
        assert_eq!(
            find(question)[0].question_tokenizer(),
            Some(QuestionTokenizer::HanBigram)
        );
        let mixed = find("T800 何时上线？");
        assert_eq!(mixed[0].relative_path(), Path::new("service.md"));
        assert!(mixed[0].match_fields().contains(MatchField::Body));

        // Simulate an older writer on the upgraded schema. It has no custom
        // tokenization function, but its ordinary write still invalidates the
        // changed row and keeps the former trigram generation searchable.
        let sqlite =
            rusqlite::Connection::open(index.catalog_directory(han_root).join("content.sqlite"))
                .unwrap();
        sqlite
            .execute_batch(
                "UPDATE docs SET folded=folded || ' legacy writer';
             UPDATE roots SET generation=generation+1;
             UPDATE research_relevance_roots SET extractor_version=2,
                 generation=(SELECT generation FROM roots WHERE roots.id=root_id);",
            )
            .unwrap();
        let stale_tokens: i64 = sqlite
            .query_row("SELECT count(*) FROM question_cjk", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stale_tokens, 0);
        drop(sqlite);
        assert!(find(question).is_empty());
        assert_eq!(
            find("如何检查启动时信号？")[0].question_tokenizer(),
            Some(QuestionTokenizer::Trigram)
        );
        let rebuilt = index.rebuild(&store, space, han_root, &cancel).unwrap();
        assert_eq!(rebuilt.reused, 0);
        assert_eq!(find(question)[0].relative_path(), Path::new("device.md"));
    }

    #[test]
    fn natural_question_facets_search_past_disallowed_top_candidates() {
        use crate::store::ReadingState;
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        let question = "How does the journal recover transactions after an outage?";
        for number in 0..SEARCH_RESULT_LIMIT + 10 {
            fs::write(source.join(format!("skip-{number:03}.md")),
                "<!-- jwm-tags: Topic -->\n# Journal recovery\nRecover transactions from the journal after an outage.\n").unwrap();
        }
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Question facets").unwrap();
        let group = store.create_collection(space, "Evidence").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let cancel = Cancellation::default();
        let mut documents = Vec::new();
        for name in ["x.md", "z.md"] {
            let path = Path::new(name);
            fs::write(source.join(path),"<!-- jwm-tags: Topic -->\n# Reviewed result\nJournal transactions are replayed after an outage with carefully verified checkpoint records and source revisions.\n").unwrap();
            let document = register_text(&mut store, space, &source, path, &cancel).unwrap();
            store
                .set_membership(space, group, document.document_id(), true)
                .unwrap();
            store
                .set_reading_state(space, document.document_id(), ReadingState::Reading)
                .unwrap();
            capture_selection(
                &mut store,
                space,
                &document,
                CaptureSelection {
                    request_id: &markdown::new_id().unwrap(),
                    range: 0..document.text().len(),
                    comment: "Reviewed",
                    markdown_hint: None,
                },
            )
            .unwrap();
            documents.push(document);
        }
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let ordinary = index
            .search_page(&store, space, question, None, SEARCH_RESULT_LIMIT, &cancel)
            .unwrap();
        assert!(ordinary.search.has_more);
        assert!(ordinary.search.hits.iter().all(|hit| {
            hit.relative_path()
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b"skip-")
        }));
        let query =
            format!("collection:Evidence status:reading has:annotation tag:Topic {question}");
        let first = index
            .search_page(&store, space, &query, None, 1, &cancel)
            .unwrap();
        assert_eq!(first.search.hits[0].relative_path(), Path::new("x.md"));
        assert!(
            first.search.hits[0]
                .match_fields()
                .contains(MatchField::Tag)
        );
        let cursor = first.next_cursor.unwrap();
        let next = index
            .search_page(&store, space, &query, Some(&cursor), 1, &cancel)
            .unwrap();
        assert_eq!(next.search.hits[0].relative_path(), Path::new("z.md"));
        assert!(next.next_cursor.is_none());
        store
            .set_reading_state(space, documents[1].document_id(), ReadingState::Organized)
            .unwrap();
        assert!(matches!(
            index.search_page(&store, space, &query, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
        let refreshed = index
            .search_page(&store, space, &query, None, 1, &cancel)
            .unwrap();
        assert_eq!(refreshed.search.hits[0].relative_path(), Path::new("x.md"));
        assert!(refreshed.next_cursor.is_none());
        store
            .set_membership(space, group, documents[0].document_id(), false)
            .unwrap();
        assert!(
            index
                .search(&store, space, &query, &cancel)
                .unwrap()
                .hits
                .is_empty()
        );
    }

    #[test]
    fn bare_exact_tags_merge_authored_and_saved_paths_between_names_and_body() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        let tag = "接触-ÉLAN";
        let title = Path::new("z-title.md");
        let filename = PathBuf::from(format!("{tag}.md"));
        let authored = Path::new("a-authored.md");
        let saved = Path::new(OsStr::from_bytes(b"b-\xff.log"));
        let body = Path::new("0-body.txt");
        let near = Path::new("z-similar.md");
        for (path, text) in [
            (title, format!("<!-- jwm-tags: {tag} -->\n\n# {tag}\n")),
            (&filename, "Test filename\n".into()),
            (
                authored,
                format!("<!-- jwm-tags: {tag} -->\n\nExperiment\n"),
            ),
            (
                saved,
                format!("A lexical match for {tag} on the same saved-tag document"),
            ),
            (body, format!("The recorded motion uses {tag} today")),
            (
                near,
                format!("<!-- jwm-tags: {tag}-other -->\n\nSimilar tag\n"),
            ),
        ] {
            fs::write(source.join(path), text).unwrap();
        }
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Engineering").unwrap();
        let other = store.create_space("Other project").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        attach_root(&mut store, other, &source).unwrap();
        let doc = register_text(&mut store, space, &source, saved, &cancel).unwrap();
        let other_doc = register_text(&mut store, other, &source, saved, &cancel).unwrap();
        let (_, binding) = store
            .document_binding(space, doc.document_id())
            .unwrap()
            .unwrap();
        store
            .set_document_tags(
                space,
                doc.document_id(),
                doc.path(),
                &binding,
                &[tag.into()],
            )
            .unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        index.rebuild(&store, space, &root, &cancel).unwrap();

        let query = "接触-élan";
        let first = index
            .search_page(&store, space, query, None, 1, &cancel)
            .unwrap();
        assert_eq!(first.search.hits[0].relative_path(), title);
        let initial_cursor = first.next_cursor.unwrap();
        store
            .set_document_tags(
                other,
                other_doc.document_id(),
                other_doc.path(),
                &binding,
                &["elsewhere".into()],
            )
            .unwrap();
        let mut cursor = Some(initial_cursor.clone());
        for (path, field) in [
            (filename.as_path(), MatchField::Filename),
            (authored, MatchField::Tag),
            (saved, MatchField::Tag),
            (body, MatchField::Body),
        ] {
            let page = index
                .search_page(&store, space, query, cursor.as_ref(), 1, &cancel)
                .unwrap();
            let [hit] = page.search.hits.as_slice() else {
                panic!("expected {path:?}")
            };
            assert_eq!(hit.relative_path(), path);
            assert!(hit.match_fields().contains(field));
            cursor = page.next_cursor;
        }
        if let Some(cursor) = cursor {
            let page = index
                .search_page(&store, space, query, Some(&cursor), 1, &cancel)
                .unwrap();
            let [hit] = page.search.hits.as_slice() else {
                panic!("expected the lexical tag prefix")
            };
            assert_eq!(hit.relative_path(), near);
            assert!(!hit.match_fields().contains(MatchField::Tag));
            assert!(page.next_cursor.is_none());
        }
        let explicit = index
            .search(&store, space, &format!("tag:{tag} {query}"), &cancel)
            .unwrap();
        assert_eq!(
            explicit
                .hits
                .iter()
                .map(TextHit::relative_path)
                .collect::<Vec<_>>(),
            [title, authored, saved]
        );
        let other_hits = index
            .search(&store, other, "type:log 接触-élan", &cancel)
            .unwrap();
        assert_eq!(other_hits.hits[0].relative_path(), saved);
        assert!(!other_hits.hits[0].match_fields().contains(MatchField::Tag));
        assert!(
            index
                .search(&store, space, "接触-élan missing", &cancel)
                .unwrap()
                .hits
                .is_empty()
        );

        store
            .set_document_tags(
                space,
                doc.document_id(),
                doc.path(),
                &binding,
                &["different".into()],
            )
            .unwrap();
        assert!(matches!(
            index.search_page(&store, space, query, Some(&initial_cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
        store
            .set_document_tags(
                space,
                doc.document_id(),
                doc.path(),
                &binding,
                &[tag.into()],
            )
            .unwrap();
        fs::rename(source.join(saved), fixture.0.join("replaced.log")).unwrap();
        fs::write(
            source.join(saved),
            format!("Replacement contains {tag} in its body"),
        )
        .unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let replaced = index
            .search(&store, space, "type:log 接触-élan", &cancel)
            .unwrap();
        let [hit] = replaced.hits.as_slice() else {
            panic!("expected the replacement lexical hit")
        };
        assert_eq!(hit.relative_path(), saved);
        assert!(!hit.match_fields().contains(MatchField::Tag));
    }

    #[test]
    fn filtered_pages_skip_untracked_candidates_and_expire_with_relevant_metadata() {
        use crate::store::ReadingState;

        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        for number in 0..=SEARCH_RESULT_LIMIT {
            fs::write(source.join(format!("skip-{number:03}.txt")), "接触约束").unwrap();
        }
        let first = Path::new("x.txt");
        let last = Path::new(OsStr::from_bytes(b"z-\xff.txt"));
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Research").unwrap();
        let external = store.create_space("Other project").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        attach_root(&mut store, external, &source).unwrap();
        let group = store.create_collection(space, "机器人 接触").unwrap();
        let track = |store: &mut Store, path| {
            fs::write(source.join(path), "接触约束").unwrap();
            let document = register_text(store, space, &source, path, &cancel).unwrap();
            store
                .set_membership(space, group, document.document_id(), true)
                .unwrap();
            capture_selection(
                store,
                space,
                &document,
                CaptureSelection {
                    request_id: &markdown::new_id().unwrap(),
                    range: 0..document.text().len(),
                    comment: "Checked",
                    markdown_hint: None,
                },
            )
            .unwrap();
            document
        };
        track(&mut store, first);
        let later = track(&mut store, last);
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let query = r#"type:note collection:"机器人 接触" status:unread has:annotation 接触"#;
        let first_page = index
            .search_page(&store, space, query, None, 1, &cancel)
            .unwrap();
        assert_eq!(first_page.search.hits[0].relative_path(), first);
        let cursor = first_page.next_cursor.unwrap();
        let other_doc = register_text(&mut store, external, &source, last, &cancel).unwrap();
        store
            .set_reading_state(external, other_doc.document_id(), ReadingState::Reading)
            .unwrap();
        let next = index
            .search_page(&store, space, query, Some(&cursor), 1, &cancel)
            .unwrap();
        assert_eq!(next.search.hits[0].relative_path(), last);
        assert!(next.next_cursor.is_none());
        store
            .set_reading_state(space, later.document_id(), ReadingState::Reading)
            .unwrap();
        assert!(matches!(
            index.search_page(&store, space, query, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));

        fs::rename(source.join(first), fixture.0.join("retired.txt")).unwrap();
        fs::write(source.join(first), "接触约束").unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        assert!(
            index
                .search(&store, space, query, &cancel)
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            index
                .search(&store, space, "type:note 接触", &cancel)
                .unwrap()
                .hits
                .len(),
            SEARCH_RESULT_LIMIT
        );
    }

    #[test]
    fn tag_pages_combine_authored_notes_and_space_tags_in_raw_path_order() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("a.md"), "<!-- jwm-tags: Lab -->\n\nEvidence").unwrap();
        fs::write(source.join("b.log"), "Evidence").unwrap();
        fs::write(
            source.join("c.md"),
            "```markdown\n<!-- jwm-tags: Lab -->\n```\n\nEvidence",
        )
        .unwrap();
        let cancel = Cancellation::default();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Engineering").unwrap();
        let other = store.create_space("Other").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        attach_root(&mut store, other, &source).unwrap();
        let log = register_text(&mut store, space, &source, Path::new("b.log"), &cancel).unwrap();
        let other_log =
            register_text(&mut store, other, &source, Path::new("b.log"), &cancel).unwrap();
        let (_, binding) = store
            .document_binding(space, log.document_id())
            .unwrap()
            .unwrap();
        store
            .set_document_tags(
                space,
                log.document_id(),
                log.path(),
                &binding,
                &["Lab".into()],
            )
            .unwrap();
        store
            .set_document_tags(
                other,
                other_log.document_id(),
                log.path(),
                &binding,
                &["elsewhere".into()],
            )
            .unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let query = "tag:LAB evidence";
        let first = index
            .search_page(&store, space, query, None, 1, &cancel)
            .unwrap();
        assert_eq!(first.search.hits[0].relative_path(), Path::new("a.md"));
        let cursor = first.next_cursor.unwrap();
        let next = index
            .search_page(&store, space, query, Some(&cursor), 1, &cancel)
            .unwrap();
        assert_eq!(next.search.hits[0].relative_path(), Path::new("b.log"));
        assert!(next.next_cursor.is_none());
        let hits = index.search(&store, other, query, &cancel).unwrap().hits;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].relative_path(), Path::new("a.md"));
        store
            .set_document_tags(space, log.document_id(), log.path(), &binding, &[])
            .unwrap();
        assert!(matches!(
            index.search_page(&store, space, query, Some(&cursor), 1, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
    }

    #[test]
    fn refresh_requests_survive_reopening_coalesce_and_check_the_writer() {
        use jwm_file_core::ScopedFlock;
        use rustix::fs::FlockOperation;
        use std::os::unix::fs::OpenOptionsExt;

        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        let state = fixture.0.join("state");
        let data = fixture.0.join("data");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("revision.md"), "first project phrase").unwrap();
        let mut store = Store::at(&data).unwrap();
        let space = store.create_space("Research").unwrap();
        let other_space = store.create_space("Other space").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&state).unwrap();
        let cancel = Cancellation::default();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        assert!(store.request_index_refresh(other_space, &root).is_err());

        let first = store.request_index_refresh(space, &root).unwrap();
        let latest = store.request_index_refresh(space, &root).unwrap();
        assert_ne!(latest, first);
        drop(store);
        let store = Store::at(&data).unwrap();
        assert_eq!(
            store.pending_index_refreshes(space).unwrap(),
            std::slice::from_ref(&latest)
        );
        assert!(matches!(
            index.run_index_refresh(&store, &first, &cancel).unwrap(),
            IndexRefreshOutcome::Superseded
        ));

        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(state.join("refresh-writer.lock"))
            .unwrap();
        let held = ScopedFlock::lock(writer, FlockOperation::NonBlockingLockExclusive).unwrap();
        fs::write(source.join("revision.md"), "current project phrase").unwrap();
        assert!(matches!(
            index.run_index_refresh(&store, &latest, &cancel).unwrap(),
            IndexRefreshOutcome::Waiting
        ));
        assert_eq!(
            index
                .search(&store, space, "first", &cancel)
                .unwrap()
                .hits
                .len(),
            1
        );
        drop(held);
        let cancelled = Cancellation::default();
        cancelled.cancel();
        assert!(matches!(
            index.run_index_refresh(&store, &latest, &cancelled),
            Err(TextIndexError::Cancelled)
        ));
        assert_eq!(
            store.pending_index_refreshes(space).unwrap(),
            std::slice::from_ref(&latest)
        );
        assert!(matches!(
            index.run_index_refresh(&store, &latest, &cancel).unwrap(),
            IndexRefreshOutcome::Indexed(scan) if scan.indexed == 1
        ));
        assert!(store.pending_index_refreshes(space).unwrap().is_empty());
        assert_eq!(
            index
                .search(&store, space, "current", &cancel)
                .unwrap()
                .hits
                .len(),
            1
        );

        let revoked = store.request_index_refresh(space, &root).unwrap();
        store.revoke_root(space, &source).unwrap();
        assert!(store.pending_index_refreshes(space).unwrap().is_empty());
        assert!(matches!(
            index.run_index_refresh(&store, &revoked, &cancel).unwrap(),
            IndexRefreshOutcome::Superseded
        ));
    }

    #[test]
    fn live_startup_publishes_saved_checkpoints_before_catch_up_scan() {
        use jwm_content_index::ResearchWork;
        use jwm_file_core::IndexChildKey;

        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let source = fixture.0.join("source");
        fs::create_dir(&source).unwrap();
        let file = source.join("note.md");
        fs::write(&file, "earlier stage").unwrap();
        let data = fixture.0.join("data");
        let state = fixture.0.join("state");
        let mut store = Store::at(&data).unwrap();
        let space = store.create_space("Research").unwrap();
        attach_root(&mut store, space, &source).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&state).unwrap();
        let cancel = Cancellation::default();
        index.rebuild(&store, space, &root, &cancel).unwrap();
        fs::write(&file, "recovered live evidence").unwrap();
        let (_held, indexed_root) = observe_root(&root).unwrap();
        let key = IndexChildKey {
            directory: PathBuf::new(),
            directory_identity: indexed_root.identity,
            name: "note.md".into(),
        };
        let mut catalog = index.existing_catalog(&root).unwrap().unwrap();
        catalog
            .enqueue_research_files(&indexed_root, &[key], &cancel)
            .unwrap();
        assert_eq!(
            catalog
                .checkpoint_research_files(&indexed_root, &cancel)
                .unwrap(),
            ResearchWork::Advanced
        );
        drop(catalog);
        drop(store);
        drop(index);

        let store = Store::at(&data).unwrap();
        let index = TextIndex::at(&state).unwrap();
        let mut watch = index
            .watch_index_source(&store, space, &root, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(
            index
                .step_index_source(&store, space, &mut watch, &cancel)
                .unwrap(),
            LiveIndexUpdate::Changed
        );
        assert!(store.pending_index_refreshes(space).unwrap().is_empty());
        assert_eq!(
            index
                .search(&store, space, "recovered", &cancel)
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            index
                .step_index_source(&store, space, &mut watch, &cancel)
                .unwrap(),
            LiveIndexUpdate::Reconcile
        );
        let job = store.pending_index_refreshes(space).unwrap().remove(0);
        assert!(
            matches!(index.run_index_refresh(&store, &job, &cancel).unwrap(), IndexRefreshOutcome::Indexed(scan) if scan.reused == 1)
        );
    }

    #[test]
    fn backlinks_show_verified_context_and_respect_space_and_revision() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let sources = fixture.0.join("sources");
        let notebooks = fixture.0.join("notebooks");
        let nested = notebooks.join("nested");
        let unrelated = fixture.0.join("unrelated");
        for root in [&sources, &nested, &unrelated] {
            fs::create_dir_all(root).unwrap();
        }
        let notes_id = "0123456789abcdef0123456789abcdef";
        let excerpt_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let source = sources.join("source.md");
        fs::write(
            &source,
            markdown::with_identity("Source evidence", notes_id),
        )
        .unwrap();

        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let research = store.create_space("Research").unwrap();
        let unrelated_space = store.create_space("Unrelated").unwrap();
        for root in [&sources, &notebooks, &nested] {
            attach_root(&mut store, research, root).unwrap();
        }
        for root in [&sources, &unrelated] {
            attach_root(&mut store, unrelated_space, root).unwrap();
        }
        let cancel = Cancellation::default();
        for (space, request_id) in [(research, excerpt_id), (unrelated_space, other_id)] {
            let open = register_text(&mut store, space, &sources, Path::new("source.md"), &cancel)
                .unwrap();
            capture_selection(
                &mut store,
                space,
                &open,
                CaptureSelection {
                    request_id,
                    range: 0..6,
                    comment: "",
                    markdown_hint: None,
                },
            )
            .unwrap();
        }

        let excerpt = markdown::excerpt_reference(excerpt_id).unwrap();
        let private = markdown::excerpt_reference(other_id).unwrap();
        let note = markdown::link(notes_id, None, "原资料");
        let cited_path = nested.join("citing 笔记.md");
        fs::write(
            &cited_path,
            format!("# Citing note\n\n上文 {excerpt} 下文\n\n{note}\n\n{private}\n\n~~~\n{excerpt}\n~~~\n"),
        )
        .unwrap();
        fs::write(unrelated.join("isolated.md"), &excerpt).unwrap();
        fs::write(notebooks.join("plain.txt"), &excerpt).unwrap();

        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        for (space, root) in [
            (research, &notebooks),
            (research, &nested),
            (unrelated_space, &unrelated),
        ] {
            let root = store
                .roots(space)
                .unwrap()
                .into_iter()
                .find(|saved| &saved.path == root)
                .unwrap();
            index.rebuild(&store, space, &root, &cancel).unwrap();
        }
        let backlinks = index
            .backlinks(&store, research, notes_id, &cancel)
            .unwrap();
        assert_eq!(backlinks.hits.len(), 2);
        assert_eq!(backlinks.unindexed_roots, 1);
        assert!(backlinks.hits.iter().all(|hit| hit.path() == cited_path));
        let context = index
            .backlink_context(&store, research, notes_id, &backlinks.hits[0], &cancel)
            .unwrap();
        assert_eq!(context.line, 3);
        assert_eq!(&context.text[context.selection], excerpt);
        assert!(context.text.contains("上文") && context.text.contains("下文"));
        assert!(matches!(
            index.backlink_context(
                &store,
                unrelated_space,
                notes_id,
                &backlinks.hits[0],
                &cancel
            ),
            Err(TextIndexError::RootNotAuthorized)
        ));
        assert!(
            index
                .backlinks(&store, unrelated_space, notes_id, &cancel)
                .unwrap()
                .hits
                .is_empty()
        );

        fs::write(&cited_path, "The citation was removed.").unwrap();
        assert!(matches!(
            index.backlink_context(&store, research, notes_id, &backlinks.hits[0], &cancel),
            Err(TextIndexError::HitExpired)
        ));
        store.revoke_root(research, &notebooks).unwrap();
        store.revoke_root(research, &nested).unwrap();
        assert!(
            index
                .backlinks(&store, research, notes_id, &cancel)
                .unwrap()
                .hits
                .is_empty()
        );
        store.remove_document(research, notes_id).unwrap();
        assert!(matches!(
            index.backlinks(&store, research, notes_id, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
    }

    #[cfg(feature = "pdf-reader")]
    #[test]
    #[ignore = "requires installed Poppler PDF tools"]
    fn backlinks_follow_saved_pdf_citations_when_the_source_is_offline() {
        use crate::pdf_workspace::{self, PdfSelection};
        use jwm_file_core::FileIdentity;

        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let sources = fixture.0.join("sources");
        fs::create_dir(&sources).unwrap();
        let paper = sources.join("evidence.pdf");
        fs::write(
            &paper,
            include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf"),
        )
        .unwrap();
        let mut store = Store::at(&fixture.0.join("data")).unwrap();
        let space = store.create_space("Research").unwrap();
        attach_root(&mut store, space, &sources).unwrap();
        let cancel = Cancellation::default();
        let metadata = paper.metadata().unwrap();
        let opened = pdf_workspace::register_expected_pdf(
            &mut store,
            space,
            &sources,
            Path::new("evidence.pdf"),
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            None,
            &cancel,
        )
        .unwrap();
        let page = pdf_workspace::read_page(&mut store, &opened, 2, 360, &cancel).unwrap();
        assert_eq!(page.text(), "Rotated evidence");
        let capture = pdf_workspace::capture_selection(
            &mut store,
            space,
            &page,
            PdfSelection {
                request_id: "cccccccccccccccccccccccccccccccc",
                range: 0..page.text().len(),
                comment: "Review this result in the design note.",
            },
        )
        .unwrap();
        let reference = markdown::excerpt_reference(&capture.id).unwrap();
        let note = sources.join("design.md");
        fs::write(
            &note,
            format!("# Design\n\nSee the PDF evidence {reference}.\n"),
        )
        .unwrap();
        fs::rename(&paper, fixture.0.join("offline.pdf")).unwrap();

        let index = TextIndex::at(&fixture.0.join("cache")).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        index.rebuild(&store, space, &root, &cancel).unwrap();
        let document = opened.document_id();
        let matches = index.backlinks(&store, space, document, &cancel).unwrap();
        assert_eq!(matches.hits.len(), 1);
        let hit = &matches.hits[0];
        assert_eq!(hit.path(), note);
        let context = index
            .backlink_context(&store, space, document, hit, &cancel)
            .unwrap();
        assert_eq!(context.line, 3);
        assert_eq!(&context.text[context.selection], reference);
        assert!(context.text.contains("See the PDF evidence"));
    }

    #[test]
    fn indexes_only_attached_roots_and_preserves_owned_records_after_cache_loss() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let data = fixture.0.join("data");
        let derived = fixture.0.join("state");
        let a = fixture.0.join("a");
        let b = fixture.0.join("b");
        let empty = fixture.0.join("empty");
        for root in [&a, &b, &empty] {
            fs::create_dir(root).unwrap();
        }
        fs::write(a.join("paper.md"), "# Paper\nplaylist-pos 短词\n").unwrap();
        fs::write(a.join("skip.png"), "unused in the text index").unwrap();
        fs::write(b.join("experiment.txt"), "Experiment playlist-pos 短词\n").unwrap();

        let mut store = Store::at(&data).unwrap();
        let research = store.create_space("Research").unwrap();
        let engineering = store.create_space("Engineering").unwrap();
        let collection = store.create_collection(research, "Evidence").unwrap();
        attach_root(&mut store, research, &a).unwrap();
        attach_root(&mut store, engineering, &b).unwrap();
        let root_a = store.roots(research).unwrap().remove(0);
        let root_b = store.roots(engineering).unwrap().remove(0);
        attach_root(&mut store, engineering, &empty).unwrap();
        let root_empty = store
            .roots(engineering)
            .unwrap()
            .into_iter()
            .find(|root| root.path == empty)
            .unwrap();
        let cancel = Cancellation::default();
        let reading =
            register_text(&mut store, research, &a, Path::new("paper.md"), &cancel).unwrap();
        store
            .set_membership(research, collection, reading.document_id(), true)
            .unwrap();
        let request_id = markdown::new_id().unwrap();
        let excerpt = capture_selection(
            &mut store,
            research,
            &reading,
            CaptureSelection {
                request_id: &request_id,
                range: 8..20,
                comment: "Review this term",
                markdown_hint: None,
            },
        )
        .unwrap();

        let index = TextIndex::at(&derived).unwrap();
        let query = "playlist-pos 短词";
        let before = index.search(&store, research, query, &cancel).unwrap();
        assert!(before.hits.is_empty());
        assert_eq!(before.unindexed_roots, std::slice::from_ref(&root_a));
        assert_eq!(fs::read_dir(&derived).unwrap().count(), 0);
        assert!(matches!(
            index.rebuild(&store, research, &root_b, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
        assert_eq!(
            index
                .rebuild(&store, research, &root_a, &cancel)
                .unwrap()
                .indexed,
            1
        );
        assert_eq!(
            index
                .rebuild(&store, engineering, &root_b, &cancel)
                .unwrap()
                .indexed,
            1
        );
        assert_eq!(
            index
                .rebuild(&store, engineering, &root_empty, &cancel)
                .unwrap()
                .indexed,
            0
        );

        let mut first = index.search(&store, research, query, &cancel).unwrap();
        assert!(first.unindexed_roots.is_empty());
        assert!(first.unavailable_roots.is_empty());
        assert_eq!(first.hits.len(), 1);
        let hit_a = first.hits.remove(0);
        assert_eq!(hit_a.path(), a.join("paper.md"));
        assert_eq!(hit_a.title(), "Paper");
        assert_eq!(hit_a.relative_path(), Path::new("paper.md"));
        assert_eq!(hit_a.root(), &root_a);
        let source = index.confirm(&store, research, &hit_a, &cancel).unwrap();
        assert!(source.read_text(&cancel).unwrap().text.contains(query));
        let mut second = index.search(&store, engineering, query, &cancel).unwrap();
        assert!(second.unindexed_roots.is_empty());
        assert_eq!(second.hits.len(), 1);
        let hit_b = second.hits.remove(0);
        assert_eq!(hit_b.path(), b.join("experiment.txt"));
        assert!(matches!(
            index.confirm(&store, engineering, &hit_a, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));

        index.rebuild(&store, research, &root_a, &cancel).unwrap();
        assert!(matches!(
            index.confirm(&store, research, &hit_a, &cancel),
            Err(TextIndexError::HitExpired)
        ));
        let held_roots = store.roots(engineering).unwrap();
        attach_root(&mut store, engineering, &a).unwrap();
        assert!(matches!(
            index.search_expected_roots(&store, engineering, &held_roots, query, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
        let shared = index.search(&store, engineering, query, &cancel).unwrap();
        assert_eq!(shared.hits.len(), 2);
        assert_eq!(shared.hits[0].root(), &root_a);
        assert_eq!(shared.hits[1].root(), &root_b);
        let latest_a = index
            .search(&store, research, query, &cancel)
            .unwrap()
            .hits
            .remove(0);
        store.revoke_root(research, &a).unwrap();
        assert!(
            index
                .search(&store, research, query, &cancel)
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(matches!(
            index.confirm(&store, research, &latest_a, &cancel),
            Err(TextIndexError::RootNotAuthorized)
        ));
        assert_eq!(
            index
                .search(&store, engineering, query, &cancel)
                .unwrap()
                .hits
                .len(),
            2
        );

        fs::rename(&b, fixture.0.join("saved-b")).unwrap();
        fs::create_dir(&b).unwrap();
        let offline = index.search(&store, engineering, query, &cancel).unwrap();
        assert_eq!(offline.hits.len(), 1);
        assert_eq!(offline.unavailable_roots, std::slice::from_ref(&root_b));
        assert!(matches!(
            index.confirm(&store, engineering, &hit_b, &cancel),
            Err(TextIndexError::RootUnavailable)
        ));

        fs::remove_dir_all(&derived).unwrap();
        let index = TextIndex::at(&derived).unwrap();
        assert!(matches!(
            index.confirm(&store, engineering, &shared.hits[0], &cancel),
            Err(TextIndexError::NotIndexed)
        ));
        let missing = index.search(&store, engineering, query, &cancel).unwrap();
        assert!(missing.hits.is_empty());
        assert_eq!(missing.unindexed_roots, [root_a, root_empty]);
        assert_eq!(fs::read_dir(&derived).unwrap().count(), 0);
        let reopened = Store::at(&data).unwrap();
        assert_eq!(
            reopened.documents(research, Some(collection)).unwrap()[0].id,
            reading.document_id()
        );
        assert_eq!(
            reopened.excerpts(research, reading.document_id()).unwrap(),
            [excerpt]
        );
        assert!(a.join("paper.md").is_file());
    }

    #[test]
    fn keyset_pages_follow_raw_paths_and_expire_on_authorization_or_catalog_changes() {
        let _worker = INDEX_TEST.lock().unwrap();
        let fixture = Fixture::new();
        let data = fixture.0.join("data");
        let first = fixture.0.join("a");
        let second = fixture.0.join("b");
        let waiting = fixture.0.join("c");
        let mut store = Store::at(&data).unwrap();
        let space = store.create_space("Paged research").unwrap();
        let other_space = store.create_space("Another space").unwrap();
        let index = TextIndex::at(&fixture.0.join("state")).unwrap();
        let cancel = Cancellation::default();
        let mut expected = Vec::new();
        for root in [&first, &second] {
            fs::create_dir_all(root.join("article")).unwrap();
            for number in 0..131 {
                let relative = PathBuf::from(format!("article-{number:03}.txt"));
                fs::write(root.join(&relative), "exact needle 短词").unwrap();
                expected.push((root.clone(), relative));
            }
            for name in [&b"article/inside.md"[..], &b"\xff.md"[..]] {
                let relative = PathBuf::from(OsStr::from_bytes(name));
                fs::write(root.join(&relative), "exact needle 短词").unwrap();
                expected.push((root.clone(), relative));
            }
        }
        fs::create_dir(&waiting).unwrap();
        for root in [&first, &second, &waiting] {
            attach_root(&mut store, space, root).unwrap();
            attach_root(&mut store, other_space, root).unwrap();
        }
        let roots = store.roots(space).unwrap();
        for root in &roots[..2] {
            assert_eq!(
                index.rebuild(&store, space, root, &cancel).unwrap().indexed,
                133
            );
        }
        // An authorization may exist with no published catalog generation.
        let (_held, waiting_index_root) = observe_root(&roots[2]).unwrap();
        Catalog::at(&index.catalog_directory(&roots[2]))
            .unwrap()
            .enable(&waiting_index_root)
            .unwrap();

        // SQLite compares the path BLOBs directly, unlike Path's component order.
        expected.sort_by(|(root_a, path_a), (root_b, path_b)| {
            (root_a.as_os_str().as_bytes(), path_a.as_os_str().as_bytes())
                .cmp(&(root_b.as_os_str().as_bytes(), path_b.as_os_str().as_bytes()))
        });
        let query = "needle 短词";
        let unpaged = index.search(&store, space, query, &cancel).unwrap();
        assert_eq!(unpaged.hits.len(), SEARCH_RESULT_LIMIT);
        assert!(unpaged.has_more);
        let initial = index
            .search_page(&store, space, query, None, 100, &cancel)
            .unwrap();
        let first_cursor = initial.next_cursor.as_ref().unwrap().clone();
        assert_eq!(initial.search.hits.len(), 100);
        assert_eq!(initial.search.unindexed_roots, &roots[2..]);
        assert!(initial.search.unavailable_roots.is_empty());
        assert!(matches!(
            index.search_page_expected_roots(
                &store,
                space,
                &roots[..2],
                TextPageRequest {
                    query,
                    cursor: None,
                    limit: 100
                },
                &cancel,
            ),
            Err(TextIndexError::RootNotAuthorized)
        ));
        let rewind = first_cursor.rewind();
        let rewound = index
            .search_page_expected_roots(
                &store,
                space,
                &roots,
                TextPageRequest {
                    query,
                    cursor: Some(&rewind),
                    limit: 100,
                },
                &cancel,
            )
            .unwrap();
        assert!(
            rewound.search.hits.iter().map(TextHit::path).eq(initial
                .search
                .hits
                .iter()
                .map(TextHit::path))
        );
        let mut page = initial;
        let mut actual = Vec::new();
        loop {
            assert!(page.search.hits.len() <= 100);
            actual.extend(
                page.search
                    .hits
                    .iter()
                    .map(|hit| (hit.root().path.clone(), hit.relative_path().to_path_buf())),
            );
            let Some(cursor) = page.next_cursor else {
                break;
            };
            assert!(page.search.has_more);
            page = index
                .search_page(&store, space, query, Some(&cursor), 100, &cancel)
                .unwrap();
        }
        assert!(!page.search.has_more);
        assert_eq!(actual, expected);

        assert!(matches!(
            index.search_page(
                &store,
                space,
                "NEEDLE 短词",
                Some(&first_cursor),
                100,
                &cancel
            ),
            Err(TextIndexError::CursorExpired)
        ));
        assert!(matches!(
            index.search_page(
                &store,
                other_space,
                query,
                Some(&first_cursor),
                100,
                &cancel
            ),
            Err(TextIndexError::CursorExpired)
        ));
        store
            .create_collection(space, "Unrelated metadata")
            .unwrap();
        assert!(
            index
                .search_page(&store, space, query, Some(&first_cursor), 100, &cancel)
                .is_ok()
        );

        let fresh = || {
            index
                .search_page(&store, space, query, None, 100, &cancel)
                .unwrap()
                .next_cursor
                .unwrap()
        };
        let expired = |cursor: &TextSearchCursor| {
            assert!(matches!(
                index.search_page(&store, space, query, Some(cursor), 100, &cancel),
                Err(TextIndexError::CursorExpired)
            ));
        };

        index.rebuild(&store, space, &roots[0], &cancel).unwrap();
        expired(&first_cursor);
        let before_waiting = fresh();
        fs::write(waiting.join("late.txt"), "late needle 短词").unwrap();
        index.rebuild(&store, space, &roots[2], &cancel).unwrap();
        expired(&before_waiting);

        let before_copy = fresh();
        let database = index.catalog_directory(&roots[1]).join("content.sqlite");
        let previous_database = fixture.0.join("previous.sqlite");
        fs::rename(&database, &previous_database).unwrap();
        fs::copy(&previous_database, &database).unwrap();
        expired(&before_copy);

        let before_replacement = fresh();
        assert_eq!(
            before_replacement.snapshot.roots[1].scope,
            before_copy.snapshot.roots[1].scope
        );
        let previous_root = fixture.0.join("previous-b");
        fs::rename(&second, &previous_root).unwrap();
        fs::create_dir(&second).unwrap();
        expired(&before_replacement);
        fs::remove_dir(&second).unwrap();
        fs::rename(&previous_root, &second).unwrap();

        let before_reattach = fresh();
        store.revoke_root(space, &second).unwrap();
        attach_root(&mut store, space, &second).unwrap();
        assert_eq!(store.roots(space).unwrap(), roots);
        assert!(matches!(
            index.search_page(&store, space, query, Some(&before_reattach), 100, &cancel),
            Err(TextIndexError::CursorExpired)
        ));
    }
}
