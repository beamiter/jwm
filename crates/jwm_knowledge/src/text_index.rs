//! Rebuildable Markdown and plain-text catalogs for authorized knowledge roots.

use crate::{
    local_source,
    store::{Root, SpaceId, Store, StoreError},
};
use jwm_content_index::{
    Hit, Kind, Root as IndexRoot, SEARCH_QUERY_MAX_BYTES, SEARCH_RESULT_LIMIT, Scan,
    Store as Catalog,
};
use jwm_file_core::{Cancellation, DirectoryHandle, PreviewSource};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, DirBuilder},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
    },
    path::{Path, PathBuf},
};

pub use jwm_content_index::TEXT_BODY_INDEX_BYTES;

#[derive(Debug)]
pub enum TextIndexError {
    State(io::Error),
    Store(StoreError),
    Catalog(Box<dyn std::error::Error + Send + Sync>),
    RootNotAuthorized,
    RootUnavailable,
    NotIndexed,
    HitExpired,
    Cancelled,
    QueryTooLong,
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
            Self::Cancelled => out.write_str("Knowledge search was cancelled"),
            Self::QueryTooLong => write!(
                out,
                "Knowledge query exceeds {SEARCH_QUERY_MAX_BYTES} bytes"
            ),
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
}

impl TextHit {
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
        check_active(cancel)?;
        require_attachment(store, space, root)?;
        let (_held, index_root) = observe_root(root)?;
        let mut catalog = Catalog::at(&self.catalog_directory(root))?;
        catalog.enable(&index_root)?;
        let scan = catalog.rebuild_text(&index_root, cancel, || {
            require_attachment(store, space, root)?;
            observe_root(root)?;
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
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err(TextIndexError::QueryTooLong);
        }
        check_active(cancel)?;
        if store.roots(space)? != roots {
            return Err(TextIndexError::RootNotAuthorized);
        }
        let mut result = TextSearch::default();
        let mut searched = Vec::new();
        for root in roots {
            check_active(cancel)?;
            let Ok((_held, index_root)) = observe_root(root) else {
                result.unavailable_roots.push(root.clone());
                continue;
            };
            let Some(catalog) = self.existing_catalog(root)? else {
                result.unindexed_roots.push(root.clone());
                continue;
            };
            if !catalog.indexed(&index_root)? {
                result.unindexed_roots.push(root.clone());
                continue;
            }
            let matches =
                catalog.search_roots(std::slice::from_ref(&index_root), query, Some(Kind::Note))?;
            let remaining = SEARCH_RESULT_LIMIT - result.hits.len();
            result.has_more |= matches.has_more || matches.hits.len() > remaining;
            result
                .hits
                .extend(matches.hits.into_iter().take(remaining).map(|hit| TextHit {
                    space,
                    root: root.clone(),
                    hit,
                }));
            searched.push(root);
        }
        for root in searched {
            check_active(cancel)?;
            observe_root(root)?;
        }
        check_active(cancel)?;
        if store.roots(space)? != roots {
            return Err(TextIndexError::RootNotAuthorized);
        }
        Ok(result)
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

fn check_active(cancel: &Cancellation) -> Result<()> {
    cancel.check().map_err(|_| TextIndexError::Cancelled)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        markdown,
        text_workspace::{CaptureSelection, attach_root, capture_selection, register_text},
    };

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
    fn indexes_only_attached_roots_and_preserves_owned_records_after_cache_loss() {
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
}
