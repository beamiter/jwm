//! The local collect, read, capture and reopen workflow for Markdown and text.
//! Callers perform these operations on a worker and retain the displayed snapshot
//! while a selection is being made.

#[cfg(feature = "text-index")]
use crate::text_index::{TextHit, TextIndex, TextIndexError};
use crate::{
    anchors::{
        AnchorResolution, AnchorUnavailable, MarkdownHint, SourceText, SourceUnavailable,
        TextAnchor,
    },
    local_source::{self, LocalIdentity, LocalSourceError, LocalText},
    markdown,
    store::{CollectionId, Excerpt, FileObservation, Root, SpaceId, Store, StoreError, VersionId},
};
use jwm_file_core::{Cancellation, FileIdentity};
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    ops::Range,
    path::{Path, PathBuf},
};

const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;
const IDENTITY_BYTES: usize = LocalIdentity::KEY_BYTES;
const METADATA_BYTES: usize = 56;
const FINGERPRINT_BYTES: usize = METADATA_BYTES + 32;

#[derive(Debug)]
pub enum TextWorkspaceError {
    Store(StoreError),
    Source(LocalSourceError),
    #[cfg(feature = "text-index")]
    Index(TextIndexError),
    Unavailable(SourceUnavailable),
    UnsupportedFormat,
    InvalidSelection,
}

impl fmt::Display for TextWorkspaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(out),
            Self::Source(error) => error.fmt(out),
            #[cfg(feature = "text-index")]
            Self::Index(error) => error.fmt(out),
            Self::Unavailable(reason) => out.write_str(match reason {
                SourceUnavailable::Missing => "The source file is missing",
                SourceUnavailable::Offline => "The source root is unavailable",
                SourceUnavailable::Replaced => "The source file or root was replaced",
                SourceUnavailable::IdentityConflict => {
                    "The document has conflicting Notes identity metadata"
                }
                SourceUnavailable::Unverified => "The source could not be verified in this space",
            }),
            Self::UnsupportedFormat => out.write_str("Select a Markdown or plain text document"),
            Self::InvalidSelection => out.write_str("Select text within the displayed source"),
        }
    }
}

impl std::error::Error for TextWorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Source(error) => Some(error),
            #[cfg(feature = "text-index")]
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LocalSourceError> for TextWorkspaceError {
    fn from(error: LocalSourceError) -> Self {
        Self::Source(error)
    }
}

impl From<StoreError> for TextWorkspaceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotesIdConflict => Self::Unavailable(SourceUnavailable::IdentityConflict),
            StoreError::RootNotAuthorized => Self::Unavailable(SourceUnavailable::Unverified),
            StoreError::SourceChanged => Self::Unavailable(SourceUnavailable::Replaced),
            error => Self::Store(error),
        }
    }
}

type Result<T> = std::result::Result<T, TextWorkspaceError>;

/// A specific version of a registered document, ready for display and capture.
#[derive(Debug)]
pub struct OpenText {
    space: SpaceId,
    document_id: String,
    version: VersionId,
    fingerprint: [u8; FINGERPRINT_BYTES],
    path: PathBuf,
    text: String,
}

impl OpenText {
    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn version(&self) -> VersionId {
        self.version
    }
}

pub struct CaptureSelection<'a> {
    pub request_id: &'a str,
    pub range: Range<usize>,
    pub comment: &'a str,
    pub markdown_hint: Option<MarkdownHint>,
}

#[derive(Debug)]
pub struct ReopenedExcerpt {
    pub resolution: AnchorResolution,
    pub source: Option<OpenText>,
}

/// Attaches a directory after the user explicitly selects it for this space.
pub fn attach_root(store: &mut Store, space: SpaceId, path: &Path) -> Result<()> {
    attach(store, space, path, None)
}

/// Attaches the directory only if it still matches the Files view selection.
pub fn attach_expected_root(
    store: &mut Store,
    space: SpaceId,
    path: &Path,
    expected: FileIdentity,
) -> Result<()> {
    attach(store, space, path, Some(expected))
}

fn attach(
    store: &mut Store,
    space: SpaceId,
    path: &Path,
    expected: Option<FileIdentity>,
) -> Result<()> {
    let identity = local_source::root_identity(path)?;
    if expected.is_some_and(|expected| identity.file_identity() != expected) {
        return Err(TextWorkspaceError::Unavailable(SourceUnavailable::Replaced));
    }
    store.allow_root(space, path, &identity.key_bytes())?;
    Ok(())
}

/// Registers a selected source under an existing root and returns its first read.
pub fn register_text(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    cancel: &Cancellation,
) -> Result<OpenText> {
    register(store, space, root, relative, None, None, cancel)
}

/// Registers the Files view's selected file using its observed file identity.
pub fn register_expected_text(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: FileIdentity,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenText> {
    register(
        store,
        space,
        root,
        relative,
        Some(expected),
        collection,
        cancel,
    )
}

/// Verify an explicitly chosen search hit before reading or collecting its version.
#[cfg(feature = "text-index")]
pub fn register_indexed_text(
    index: &TextIndex,
    store: &mut Store,
    space: SpaceId,
    hit: &TextHit,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenText> {
    let relative = hit.relative_path();
    require_text(relative)?;
    let root = hit.root();
    let descriptor = index
        .confirm(store, space, hit, cancel)
        .map_err(TextWorkspaceError::Index)?;
    let identity = verify_root(root)?;
    let local = local_source::read_indexed_text(
        &root.path,
        identity,
        relative,
        descriptor,
        MAX_TEXT_BYTES,
        cancel,
    )?;
    VerifiedText::new(&root.path, identity, relative, local)?.register(store, space, collection)
}

fn register(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: Option<FileIdentity>,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenText> {
    require_text(relative)?;
    let authorized = store
        .roots(space)?
        .into_iter()
        .find(|saved| saved.path == root)
        .ok_or(TextWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ))?;
    let root = authorized.path.as_path();
    let root_identity = verify_root(&authorized)?;
    let source = match expected {
        Some(identity) => local_source::read_selected_text(
            root,
            root_identity,
            relative,
            identity,
            MAX_TEXT_BYTES,
            cancel,
        ),
        None => local_source::read_text(root, root_identity, relative, MAX_TEXT_BYTES, cancel),
    }?;
    VerifiedText::new(root, root_identity, relative, source)?.register(store, space, collection)
}

/// Reads the registered document through a bound root and records the observed version.
pub fn open_text(
    store: &mut Store,
    space: SpaceId,
    document_id: &str,
    cancel: &Cancellation,
) -> Result<OpenText> {
    let (path, identity) =
        store
            .document_binding(space, document_id)?
            .ok_or(TextWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ))?;
    require_text(&path)?;
    let root = store
        .roots(space)?
        .into_iter()
        .filter(|root| path.starts_with(&root.path))
        .max_by_key(|root| root.path.components().count())
        .ok_or(TextWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ))?;
    let relative = path
        .strip_prefix(&root.path)
        .map_err(|_| TextWorkspaceError::Unavailable(SourceUnavailable::Unverified))?;
    let root_identity = verify_root(&root)?;
    let (identity_key, fallback) = split_source_key(&identity)?;
    let source = local_source::read_bound_text(
        &root.path,
        root_identity,
        relative,
        identity_key,
        fallback.map(|key| &key[..METADATA_BYTES]),
        MAX_TEXT_BYTES,
        cancel,
    )
    .map_err(|error| {
        if fallback.is_some() && matches!(error, LocalSourceError::Changed) {
            TextWorkspaceError::Unavailable(SourceUnavailable::Unverified)
        } else {
            classify_read_error(error)
        }
    })?;
    let verified = VerifiedText::new(&root.path, root_identity, relative, source)?;
    if identity != verified.source_key {
        return Err(TextWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ));
    }
    let version = store.register_document_version(space, document_id, verified.observation())?;
    Ok(verified.into_open(space, document_id.to_owned(), version))
}

/// Captures exactly what was selected in the retained displayed version.
pub fn capture_selection(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenText,
    selection: CaptureSelection<'_>,
) -> Result<Excerpt> {
    if space != displayed.space {
        return Err(TextWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ));
    }
    let anchor = match selection.markdown_hint {
        Some(hint) => TextAnchor::capture_markdown(displayed.text(), selection.range, hint),
        None => TextAnchor::capture(displayed.text(), selection.range),
    }
    .ok_or(TextWorkspaceError::InvalidSelection)?;
    let excerpt = Excerpt {
        id: selection.request_id.to_owned(),
        version: displayed.version,
        anchor,
        comment: selection.comment.to_owned(),
    };
    store.capture(space, &excerpt)?;
    Ok(excerpt)
}

/// Reopens a captured source when verified, and resolves against its current text.
/// The original quote and anchor stay attached to their captured version.
pub fn reopen_excerpt(
    store: &mut Store,
    space: SpaceId,
    excerpt: &Excerpt,
    cancel: &Cancellation,
) -> Result<ReopenedExcerpt> {
    let Some(captured) = store.version(excerpt.version)? else {
        return Ok(unavailable(SourceUnavailable::Missing));
    };
    let opened = match open_text(store, space, &captured.document_id, cancel) {
        Ok(opened) => opened,
        Err(TextWorkspaceError::Unavailable(reason)) => return Ok(unavailable(reason)),
        Err(TextWorkspaceError::UnsupportedFormat) => {
            return Ok(unavailable(SourceUnavailable::Unverified));
        }
        Err(error) => return Err(error),
    };
    let text = if opened.fingerprint == captured.fingerprint.as_slice() {
        SourceText::Unchanged(opened.text())
    } else {
        SourceText::Updated(opened.text())
    };
    Ok(ReopenedExcerpt {
        resolution: excerpt.anchor.resolve(text),
        source: Some(opened),
    })
}

fn unavailable(reason: SourceUnavailable) -> ReopenedExcerpt {
    ReopenedExcerpt {
        resolution: AnchorResolution::Unavailable(AnchorUnavailable::Source(reason)),
        source: None,
    }
}

/// Whether the file name is a supported Markdown or plain-text source type.
pub fn supports_text(path: &Path) -> bool {
    is_markdown(path)
        || path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
}

fn is_markdown(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
    })
}

fn require_text(path: &Path) -> Result<()> {
    if supports_text(path) {
        Ok(())
    } else {
        Err(TextWorkspaceError::UnsupportedFormat)
    }
}

fn verify_root(saved: &Root) -> Result<LocalIdentity> {
    let observed = local_source::root_identity(&saved.path).map_err(|error| match error {
        LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            TextWorkspaceError::Unavailable(SourceUnavailable::Offline)
        }
        error => classify_read_error(error),
    })?;
    if saved.identity != observed.key_bytes() {
        return Err(TextWorkspaceError::Unavailable(SourceUnavailable::Replaced));
    }
    Ok(observed)
}

fn classify_read_error(error: LocalSourceError) -> TextWorkspaceError {
    let reason = match error {
        LocalSourceError::Changed | LocalSourceError::NotRegular => SourceUnavailable::Replaced,
        LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            SourceUnavailable::Missing
        }
        LocalSourceError::Cancelled => return TextWorkspaceError::Source(error),
        _ => SourceUnavailable::Unverified,
    };
    TextWorkspaceError::Unavailable(reason)
}

fn split_source_key(encoded: &[u8]) -> Result<(&[u8], Option<&[u8]>)> {
    if encoded.len() >= IDENTITY_BYTES {
        let (identity, suffix) = encoded.split_at(IDENTITY_BYTES);
        match suffix.len() {
            0 => return Ok((identity, None)),
            FINGERPRINT_BYTES => return Ok((identity, Some(suffix))),
            _ => {}
        }
    }
    Err(TextWorkspaceError::Unavailable(
        SourceUnavailable::Unverified,
    ))
}

struct VerifiedText<'a> {
    root: &'a Path,
    relative: &'a Path,
    root_key: [u8; IDENTITY_BYTES],
    source_key: Vec<u8>,
    fingerprint: [u8; FINGERPRINT_BYTES],
    notes_id: Option<String>,
    text: String,
}

impl<'a> VerifiedText<'a> {
    fn new(
        root: &'a Path,
        root_identity: LocalIdentity,
        relative: &'a Path,
        source: LocalText,
    ) -> Result<Self> {
        let notes_id = if is_markdown(relative) {
            markdown::document_id(&source.text)
                .map_err(|_| TextWorkspaceError::Unavailable(SourceUnavailable::IdentityConflict))?
        } else {
            None
        };
        let mut fingerprint = [0; FINGERPRINT_BYTES];
        fingerprint[..METADATA_BYTES].copy_from_slice(&source.version.cache_key_bytes());
        fingerprint[METADATA_BYTES..].copy_from_slice(&Sha256::digest(source.text.as_bytes()));
        let mut source_key = source.identity.key_bytes().to_vec();
        if source.identity.birth_time.is_none() {
            source_key.extend_from_slice(&fingerprint);
        }
        Ok(Self {
            root,
            relative,
            root_key: root_identity.key_bytes(),
            source_key,
            fingerprint,
            notes_id,
            text: source.text,
        })
    }

    fn observation(&self) -> FileObservation<'_> {
        FileObservation {
            root_path: self.root,
            root_identity: &self.root_key,
            relative_path: self.relative,
            source_identity: &self.source_key,
            version_fingerprint: &self.fingerprint,
            notes_id: self.notes_id.as_deref(),
        }
    }

    fn register(
        self,
        store: &mut Store,
        space: SpaceId,
        collection: Option<CollectionId>,
    ) -> Result<OpenText> {
        let (document_id, version) = match collection {
            Some(collection) => {
                store.register_file_in_collection(space, collection, self.observation())
            }
            None => store.register_file(space, self.observation()),
        }?;
        Ok(self.into_open(space, document_id, version))
    }

    fn into_open(self, space: SpaceId, document_id: String, version: VersionId) -> OpenText {
        OpenText {
            space,
            document_id,
            version,
            fingerprint: self.fingerprint,
            path: self.root.join(self.relative),
            text: self.text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::MetadataExt};

    const NOTE_ID: &str = "0123456789abcdef0123456789abcdef";
    const BLOCK_ID: &str = "fedcba9876543210fedcba9876543210";
    const CAPTURE_ID: &str = "0123456789abcdeffedcba9876543210";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().canonicalize().unwrap().join(format!(
                "jwm-text-workspace-{}",
                markdown::new_id().unwrap()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn store(&self) -> Store {
            Store::at(&self.0.join("knowledge")).unwrap()
        }

        fn source_dir(&self) -> PathBuf {
            let path = self.0.join("sources");
            fs::create_dir(&path).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn file_identity(path: &Path) -> FileIdentity {
        let metadata = fs::metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    #[cfg(feature = "text-index")]
    #[test]
    fn collects_only_an_explicitly_chosen_current_search_hit() {
        let fixture = Fixture::new();
        let root = fixture.source_dir();
        let target = root.join("trial.txt");
        fs::write(&target, "original trial evidence").unwrap();
        let cancel = Cancellation::default();
        let mut store = fixture.store();
        let space = store.create_space("Experiments").unwrap();
        let collection = store.create_collection(space, "Evidence").unwrap();
        attach_root(&mut store, space, &root).unwrap();
        let root = store.roots(space).unwrap().remove(0);
        let index = TextIndex::at(&fixture.0.join("catalog")).unwrap();

        index.rebuild(&store, space, &root, &cancel).unwrap();
        let hit = index
            .search(&store, space, "trial", &cancel)
            .unwrap()
            .hits
            .remove(0);
        assert!(store.documents(space, None).unwrap().is_empty());

        index.rebuild(&store, space, &root, &cancel).unwrap();
        assert!(matches!(
            register_indexed_text(&index, &mut store, space, &hit, Some(collection), &cancel),
            Err(TextWorkspaceError::Index(TextIndexError::HitExpired))
        ));
        let hit = index
            .search(&store, space, "trial", &cancel)
            .unwrap()
            .hits
            .remove(0);
        let current = "revised trial evidence from a different run";
        fs::write(&target, current).unwrap();
        assert!(matches!(
            register_indexed_text(&index, &mut store, space, &hit, Some(collection), &cancel),
            Err(TextWorkspaceError::Index(TextIndexError::HitExpired))
        ));
        assert!(store.documents(space, None).unwrap().is_empty());

        index.rebuild(&store, space, &root, &cancel).unwrap();
        let hit = index
            .search(&store, space, "trial", &cancel)
            .unwrap()
            .hits
            .remove(0);
        let opened =
            register_indexed_text(&index, &mut store, space, &hit, Some(collection), &cancel)
                .unwrap();
        assert_eq!(opened.text(), current);
        assert_eq!(opened.path(), &target);
        assert_eq!(
            store.documents(space, Some(collection)).unwrap()[0].id,
            opened.document_id()
        );
    }

    #[test]
    fn captures_markdown_and_reopens_a_persisted_excerpt_after_edits() {
        let fixture = Fixture::new();
        let root = fixture.source_dir();
        let relative = Path::new("research.MD");
        let path = root.join(relative);
        let original = format!(
            "# 研究\n\n<!-- jwm-block-id: {BLOCK_ID} -->\n原文证据。\n\n<!-- jwm-document-id: {NOTE_ID} -->\n"
        );
        fs::write(&path, &original).unwrap();
        let cancel = Cancellation::default();
        let mut store = fixture.store();
        let space = store.create_space("Research").unwrap();
        let start = original.find("证据").unwrap();
        let range = start..start + "证据".len();
        let selected = file_identity(&path);
        assert!(matches!(
            register_expected_text(&mut store, space, &root, relative, selected, None, &cancel),
            Err(TextWorkspaceError::Unavailable(
                SourceUnavailable::Unverified
            ))
        ));
        attach_expected_root(&mut store, space, &root, file_identity(&root)).unwrap();
        let opened =
            register_expected_text(&mut store, space, &root, relative, selected, None, &cancel)
                .unwrap();
        assert_eq!(opened.document_id(), NOTE_ID);
        assert_eq!(opened.path(), &path);
        assert_eq!(opened.text(), original);
        let selection = || CaptureSelection {
            request_id: CAPTURE_ID,
            range: range.clone(),
            comment: "核对研究结论",
            markdown_hint: Some(MarkdownHint {
                block_id: Some(BLOCK_ID.to_owned()),
                heading_path: vec!["研究".to_owned()],
            }),
        };
        let captured = capture_selection(&mut store, space, &opened, selection()).unwrap();
        assert_eq!(
            capture_selection(&mut store, space, &opened, selection()).unwrap(),
            captured
        );
        drop(store);

        let mut store = fixture.store();
        assert_eq!(
            store.excerpts(space, NOTE_ID).unwrap(),
            std::slice::from_ref(&captured)
        );
        let reopened = reopen_excerpt(&mut store, space, &captured, &cancel).unwrap();
        assert_eq!(
            reopened.resolution,
            AnchorResolution::Exact(range.clone().into())
        );
        assert_eq!(reopened.source.unwrap().text(), original);

        let prefix = "新段落\n\n";
        fs::write(&path, format!("{prefix}{original}")).unwrap();
        let reopened = reopen_excerpt(&mut store, space, &captured, &cancel).unwrap();
        let observed_root = local_source::root_identity(&root).unwrap();
        let observed =
            local_source::read_text(&root, observed_root, relative, MAX_TEXT_BYTES, &cancel)
                .unwrap();
        if observed.identity.birth_time.is_some() {
            assert_eq!(
                reopened.resolution,
                AnchorResolution::Updated(
                    (range.start + prefix.len()..range.end + prefix.len()).into()
                )
            );
            assert_ne!(
                open_text(&mut store, space, NOTE_ID, &cancel)
                    .unwrap()
                    .version(),
                opened.version()
            );
        } else {
            assert_eq!(
                reopened.resolution,
                AnchorResolution::Unavailable(AnchorUnavailable::Source(
                    SourceUnavailable::Unverified
                ))
            );
            assert!(reopened.source.is_none());
        }
        assert_eq!(
            store.excerpts(space, NOTE_ID).unwrap(),
            std::slice::from_ref(&captured)
        );
        assert_eq!(captured.anchor.quote(), "证据");
        assert_eq!(captured.anchor.range().as_range(), Some(range));
        assert_eq!(captured.comment, "核对研究结论");
    }

    #[test]
    fn refuses_replaced_and_revoked_routes_but_preserves_the_saved_txt_quote() {
        let fixture = Fixture::new();
        let root = fixture.source_dir();
        let relative = Path::new("experiment.txt");
        let path = root.join(relative);
        let contents = format!("Evidence from trial A\n<!-- jwm-document-id: {NOTE_ID} -->\n");
        fs::write(&path, &contents).unwrap();
        let selected = file_identity(&path);
        let cancel = Cancellation::default();
        let mut store = fixture.store();
        let space = store.create_space("Experiments").unwrap();
        let unrelated = store.create_space("Other").unwrap();
        assert!(matches!(
            attach_expected_root(&mut store, space, &root, selected),
            Err(TextWorkspaceError::Unavailable(SourceUnavailable::Replaced))
        ));
        attach_root(&mut store, space, &root).unwrap();
        let opened = register_text(&mut store, space, &root, relative, &cancel).unwrap();
        let doc = opened.document_id();
        assert!(store.documents(space, None).unwrap()[0].notes_id.is_none());
        let captured = capture_selection(
            &mut store,
            space,
            &opened,
            CaptureSelection {
                request_id: CAPTURE_ID,
                range: 0..8,
                comment: "Trial A",
                markdown_hint: None,
            },
        )
        .unwrap();
        let outside = reopen_excerpt(&mut store, unrelated, &captured, &cancel).unwrap();
        assert_eq!(
            outside.resolution,
            AnchorResolution::Unavailable(AnchorUnavailable::Source(SourceUnavailable::Unverified))
        );
        assert!(outside.source.is_none());
        fs::rename(&path, root.join("held.txt")).unwrap();
        fs::write(&path, contents).unwrap();
        assert!(matches!(
            register_expected_text(&mut store, space, &root, relative, selected, None, &cancel),
            Err(TextWorkspaceError::Source(LocalSourceError::Changed))
        ));
        let replaced = reopen_excerpt(&mut store, space, &captured, &cancel).unwrap();
        assert!(matches!(
            replaced.resolution,
            AnchorResolution::Unavailable(AnchorUnavailable::Source(
                SourceUnavailable::Replaced | SourceUnavailable::Unverified
            ))
        ));
        assert!(replaced.source.is_none());

        store.revoke_root(space, &root).unwrap();
        let revoked = reopen_excerpt(&mut store, space, &captured, &cancel).unwrap();
        assert_eq!(
            revoked.resolution,
            AnchorResolution::Unavailable(AnchorUnavailable::Source(SourceUnavailable::Unverified))
        );
        assert!(revoked.source.is_none());
        assert_eq!(store.excerpts(space, doc).unwrap(), [captured]);
    }
}
