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
        ExcerptSearchCursor, ExcerptSearchHit, ExcerptSearchKind, Root, SpaceId, Store, StoreError,
    },
};
use jwm_content_index::{
    Hit, Kind, RankedResearchRequest, ResearchRank, Root as IndexRoot, SEARCH_QUERY_MAX_BYTES,
    SEARCH_RESULT_LIMIT, Scan, Scope, Store as Catalog, literal_search_tag, research_terms,
};
use jwm_file_core::{Cancellation, DirectoryHandle, PreviewSource};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fmt,
    fs::{self, DirBuilder},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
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
}

impl TextHit {
    fn from_catalog(space: SpaceId, root: Root, hit: Hit) -> Self {
        Self {
            space,
            root,
            hit,
            rank: ResearchRank::Lexical,
            fields: MatchFields::default(),
        }
    }

    pub fn match_fields(&self) -> &MatchFields {
        &self.fields
    }

    pub fn is_exact_name_match(&self) -> bool {
        matches!(
            self.rank,
            ResearchRank::ExactTitle | ResearchRank::ExactFilename
        )
    }

    pub fn ranks_before_saved_excerpts(&self) -> bool {
        self.rank < ResearchRank::Lexical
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
}

impl TextSearchCursor {
    /// Return to the first batch of the same snapshot after validating it again.
    pub fn rewind(&self) -> Self {
        Self {
            snapshot: self.snapshot.clone(),
            after: None,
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
    roots: Vec<RootGeneration>,
}

#[derive(Clone, Debug)]
struct PageKey {
    rank: ResearchRank,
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

        let mut generations = Vec::with_capacity(roots.len());
        let mut search = TextSearch::default();
        for (index, root) in roots.iter().enumerate() {
            check_active(cancel)?;
            let generation =
                self.root_generation(root, snapshot.map(|snapshot| &snapshot.roots[index]))?;
            match generation.state {
                RootState::Unavailable => search.unavailable_roots.push(root.clone()),
                RootState::Unindexed => search.unindexed_roots.push(root.clone()),
                RootState::Indexed => {}
            }
            generations.push(generation);
        }

        let mut indexes = Vec::new();
        let rank_names = !parsed.text.trim().is_empty();
        for generation in generations
            .iter()
            .filter(|root| root.state == RootState::Indexed)
        {
            check_active(cancel)?;
            let root = &generation.root;
            let scope = generation
                .scope
                .as_ref()
                .ok_or(TextIndexError::CursorExpired)?;
            let catalog = self
                .existing_catalog(root)?
                .ok_or(TextIndexError::CursorExpired)?;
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
            let names_ready = rank_names
                && catalog
                    .research_relevance_current(scope)?
                    .ok_or(TextIndexError::CursorExpired)?;
            if rank_names && !names_ready {
                search.unranked_roots.push(root.clone());
            }
            indexes.push((root, scope, catalog, authored_tags, names_ready));
        }
        let result_limit = limit;
        let key = cursor.and_then(|cursor| cursor.after.as_ref());
        'ranks: for rank in [
            ResearchRank::ExactTitle,
            ResearchRank::ExactFilename,
            ResearchRank::ExactTag,
            ResearchRank::Lexical,
        ] {
            if key.is_some_and(|key| rank < key.rank) {
                continue;
            }
            for (root, scope, catalog, authored_tags, names_ready) in &indexes {
                if (matches!(rank, ResearchRank::ExactTitle | ResearchRank::ExactFilename)
                    && !names_ready)
                    || (rank == ResearchRank::ExactTag && exact_tag.is_none())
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
                    || (rank == ResearchRank::Lexical && exact_tag_predicate.is_some());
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
                        let saved_tags = !tags.is_empty() && !hit.is_markdown();
                        if !tags.is_empty() && !saved_tags && !authored_tags {
                            continue;
                        }
                        let candidate_filter = if saved_tags {
                            &mut tagged_predicate
                        } else {
                            &mut predicate
                        };
                        if let Some(predicate) = candidate_filter {
                            check_active(cancel)?;
                            let Some(binding) = predicate.matches_path(&hit.path())? else {
                                continue;
                            };
                            if !matches_source_binding(
                                root,
                                &hit,
                                &binding.source_identity,
                                cancel,
                            )? {
                                continue;
                            }
                        }
                        if rank == ResearchRank::Lexical
                            && let Some(predicate) = &mut exact_tag_predicate
                            && let Some(binding) = predicate.matches_path(&hit.path())?
                            && matches_source_binding(root, &hit, &binding.source_identity, cancel)?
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

        for generation in &generations {
            check_active(cancel)?;
            self.root_generation(&generation.root, Some(generation))?;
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
                        roots: generations,
                    })
                }),
                after: Some(PageKey {
                    rank: last.rank,
                    root: last.root.path.clone(),
                    relative: last.relative_path().to_path_buf(),
                }),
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
        let live = observe_root(root).ok();
        let directory = self.catalog_directory(root);
        let database = database_identity(&directory)?;
        if expected.is_some_and(|expected| expected.database != database) {
            return Err(TextIndexError::CursorExpired);
        }
        let scope = if database.is_some() {
            Catalog::open_existing(&directory)?
                .ok_or(TextIndexError::CursorExpired)?
                .scope_at(&root.path)?
        } else {
            None
        };
        if database != database_identity(&directory)? {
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
        let generation = RootGeneration {
            root: root.clone(),
            state,
            database,
            scope,
        };
        if expected.is_some_and(|expected| *expected != generation) {
            return Err(TextIndexError::CursorExpired);
        }
        Ok(generation)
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

    /// Find a physical page containing all terms of the selected PDF search.
    /// Title-only and cross-page matches have no single known landing page.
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

    /// Expand a PDF hit into indexed physical pages with a complete lexical
    /// match. The source must still match the index before displaying context.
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
        let terms = research_terms(&query);
        if hit.kind() != Kind::Pdf || terms.is_empty() {
            return Ok(Vec::new());
        }
        let catalog = self
            .existing_catalog(&hit.root)?
            .ok_or(TextIndexError::NotIndexed)?;
        let pages = catalog.indexed_pdf_pages(&hit.hit)?;
        let mut found = Vec::new();
        for page in pages {
            check_active(cancel)?;
            let folded = page.text.to_lowercase();
            let mut offsets = terms.iter().map(|term| folded.find(term));
            if let Some(folded_offset) = offsets.next().flatten()
                && offsets.all(|offset| offset.is_some())
            {
                found.push(MatchingPdfText {
                    page: page.page,
                    text: page.text,
                    folded_offset,
                });
                if found.len() == limit {
                    break;
                }
            }
        }
        require_attachment(store, space, &hit.root)?;
        observe_root(&hit.root)?;
        check_active(cancel)?;
        Ok(found)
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
