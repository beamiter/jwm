//! Collect, display, capture and reopen bounded local images on a worker.

use crate::{
    anchors::SourceUnavailable,
    image_anchors::{ImageAnchor, ImageFrame, ImageSelection},
    local_source::{
        self, Binding, FINGERPRINT_BYTES, LocalSourceError, METADATA_BYTES, PinnedFile,
        same_fingerprinted_bytes, source_fingerprint, source_key, split_source_key,
    },
    store::{
        CollectionId, FileObservation, ImageExcerpt, Root, SavedExcerpt, SpaceId, Store,
        StoreError, VersionId,
    },
};
pub use jwm_file_core::PreviewSize;
use jwm_file_core::{
    Cancellation, FileIdentity, IMAGE_PREVIEW_BYTE_LIMIT, ImagePreview, PreviewError,
    PreviewFormat, decode_preview_image,
};
use jwm_markdown::references::{ExcerptDraftEdit, plan_excerpt_draft_edit};
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub enum ImageWorkspaceError {
    Store(StoreError),
    Source(LocalSourceError),
    Decode(PreviewError),
    Unavailable(SourceUnavailable),
    UnsupportedFormat,
    InvalidSelection,
}

impl fmt::Display for ImageWorkspaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(out),
            Self::Source(error) => error.fmt(out),
            Self::Decode(error) => error.fmt(out),
            Self::Unavailable(reason) => out.write_str(match reason {
                SourceUnavailable::Missing => "The image source file is missing",
                SourceUnavailable::Offline => "The image source root is unavailable",
                SourceUnavailable::Replaced => "The image source file or root was replaced",
                SourceUnavailable::IdentityConflict => "The image conflicts with a saved source",
                SourceUnavailable::Unverified => "The image could not be verified in this space",
            }),
            Self::UnsupportedFormat => out.write_str("Select a static PNG or JPEG image"),
            Self::InvalidSelection => out.write_str("Select a region inside the displayed image"),
        }
    }
}

impl std::error::Error for ImageWorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Decode(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LocalSourceError> for ImageWorkspaceError {
    fn from(error: LocalSourceError) -> Self {
        match error {
            LocalSourceError::Changed | LocalSourceError::NotRegular => {
                Self::Unavailable(SourceUnavailable::Replaced)
            }
            LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::Unavailable(SourceUnavailable::Missing)
            }
            error => Self::Source(error),
        }
    }
}

impl From<StoreError> for ImageWorkspaceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::RootNotAuthorized => Self::Unavailable(SourceUnavailable::Unverified),
            StoreError::SourceChanged => Self::Unavailable(SourceUnavailable::Replaced),
            StoreError::NotesIdConflict => Self::Unavailable(SourceUnavailable::IdentityConflict),
            error => Self::Store(error),
        }
    }
}

type Result<T> = std::result::Result<T, ImageWorkspaceError>;

/// A displayed raster tied to the exact full-frame geometry and a stored revision.
pub struct OpenImage {
    space: SpaceId,
    document_id: String,
    path: PathBuf,
    version: VersionId,
    frame: ImageFrame,
    raster: ImagePreview,
}

impl OpenImage {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    pub fn version(&self) -> VersionId {
        self.version
    }

    pub fn frame(&self) -> ImageFrame {
        self.frame
    }

    pub fn raster(&self) -> &ImagePreview {
        &self.raster
    }
}

pub struct ImageCapture<'a> {
    pub request_id: &'a str,
    pub selection: ImageSelection,
    pub comment: &'a str,
}

pub struct CollectImage {
    pub collection: Option<CollectionId>,
    pub size: PreviewSize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageAnchorUnavailable {
    Source(SourceUnavailable),
    InvalidAnchor,
    FrameMismatch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageResolution {
    Exact(ImageSelection),
    /// The same verified source contains a different revision.
    VersionChanged,
    Unavailable(ImageAnchorUnavailable),
}

pub struct ReopenedImageExcerpt {
    pub resolution: ImageResolution,
    /// The captured frame is shown only when its geometry and revision match.
    pub source: Option<OpenImage>,
}

pub fn supports_image(path: &Path) -> bool {
    format(path).is_some()
}

/// Collect a file selected in Files under an existing, authorized source root.
pub fn register_expected_image(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: FileIdentity,
    collect: CollectImage,
    cancel: &Cancellation,
) -> Result<OpenImage> {
    let root = store
        .roots(space)?
        .into_iter()
        .find(|saved| saved.path == root)
        .ok_or(ImageWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ))?;
    let image = VerifiedOriginal::read(&root, relative, Binding::Selection(expected), cancel)?;
    let (frame, raster) = image.decode(collect.size, cancel)?;
    let (document_id, version) = match collect.collection {
        Some(collection) => {
            store.register_file_in_collection(space, collection, image.observation())
        }
        None => store.register_file(space, image.observation()),
    }?;
    image.pinned.verify(cancel)?;
    Ok(OpenImage {
        space,
        document_id,
        path: root.path.join(relative),
        version,
        frame,
        raster,
    })
}

/// Display the current verified revision of a collected image.
pub fn open_image(
    store: &mut Store,
    space: SpaceId,
    document_id: &str,
    size: PreviewSize,
    cancel: &Cancellation,
) -> Result<OpenImage> {
    let bound = BoundImage::in_space(store, space, document_id)?;
    let image = bound.read(cancel)?;
    let (frame, raster) = image.decode(size, cancel)?;
    let version = store.register_document_version(space, document_id, image.observation())?;
    image.pinned.verify(cancel)?;
    Ok(OpenImage {
        space,
        document_id: document_id.into(),
        path: bound.path,
        version,
        frame,
        raster,
    })
}

/// A standalone capture request for an already registered, exact revision.
/// This is not permission to register an image or select another path.
pub struct PreparedImageCapture {
    space: SpaceId,
    document_id: String,
    version: VersionId,
    bound: BoundImage,
    frame: ImageFrame,
    fingerprint: [u8; FINGERPRINT_BYTES],
    root_revision: i64,
}

impl PreparedImageCapture {
    pub fn path(&self) -> &Path {
        &self.bound.path
    }

    pub fn version(&self) -> VersionId {
        self.version
    }
}

pub struct DisplayedImageCapture<'a> {
    /// FileVersion::cache_key_bytes() from the completed viewer decode.
    pub source_version: [u8; METADATA_BYTES],
    /// Full EXIF-oriented size, before viewer rotation or scaling.
    pub frame: ImageFrame,
    pub capture: ImageCapture<'a>,
}

/// Resolve the path selected by the user without adding a document or a
/// version. Reject ambiguous spaces and sources not yet collected as images.
pub fn prepare_registered_capture(
    store: &Store,
    path: &Path,
    cancel: &Cancellation,
) -> Result<PreparedImageCapture> {
    let (space, document_id) = store.unique_registered_path(path)?.ok_or_else(unverified)?;
    let (root_revision, roots) = store.root_authorization(space)?;
    let bound = BoundImage::in_space(store, space, &document_id)?;
    if bound.path != path || !roots.contains(&bound.root) {
        return Err(unverified());
    }
    let image = bound.read(cancel)?;
    let fingerprint = image.fingerprint;
    let version = store
        .recorded_capture_version(&document_id, path, &fingerprint)?
        .ok_or_else(unverified)?;
    // Use the same scoped decoder as citation reopen, so a viewer-only
    // encoding cannot produce an unopenable reference.
    let (frame, _) = image.decode(
        PreviewSize::Fit {
            width: 32,
            height: 32,
        },
        cancel,
    )?;
    image.pinned.verify(cancel)?;
    drop(image);
    let prepared = PreparedImageCapture {
        space,
        document_id,
        version,
        bound,
        frame,
        fingerprint,
        root_revision,
    };
    prepared.verify_registration(store)?;
    Ok(prepared)
}

impl PreparedImageCapture {
    fn verify_registration(&self, store: &Store) -> Result<()> {
        let (revision, roots) = store.root_authorization(self.space)?;
        if revision != self.root_revision || !roots.contains(&self.bound.root) {
            return Err(unverified());
        }
        if !store
            .document_binding(self.space, &self.document_id)?
            .is_some_and(|(path, key)| path == self.bound.path && key == self.bound.source_key)
            || !store.version(self.version)?.is_some_and(|saved| {
                saved.document_id == self.document_id
                    && saved.captured_path == self.bound.path
                    && saved.fingerprint == self.fingerprint
            })
        {
            return Err(unverified());
        }
        Ok(())
    }
}

fn unverified() -> ImageWorkspaceError {
    ImageWorkspaceError::Unavailable(SourceUnavailable::Unverified)
}

/// Commit pixels from the completed standalone decode to the requested
/// revision. The caller also checks that the viewer generation is current
/// and that it still owns the requesting draft at insertion.
pub fn capture_registered_selection(
    store: &mut Store,
    prepared: &PreparedImageCapture,
    displayed: DisplayedImageCapture<'_>,
    cancel: &Cancellation,
) -> Result<ImageExcerpt> {
    if displayed.source_version.as_slice() != &prepared.fingerprint[..METADATA_BYTES]
        || displayed.frame != prepared.frame
    {
        return Err(unverified());
    }
    let request = displayed.capture;
    let anchor = ImageAnchor::capture(prepared.frame, request.selection)
        .ok_or(ImageWorkspaceError::InvalidSelection)?;
    prepared.verify_registration(store)?;
    let image = prepared.bound.read(cancel)?;
    if image.fingerprint != prepared.fingerprint {
        return Err(unverified());
    }
    image.pinned.verify(cancel)?;
    prepared.verify_registration(store)?;
    let excerpt = ImageExcerpt {
        id: request.request_id.to_owned(),
        version: prepared.version,
        anchor,
        comment: request.comment.to_owned(),
    };
    store.capture_image_authorized(prepared.space, &excerpt, prepared.root_revision)?;
    Ok(excerpt)
}

/// The requesting note's position is a byte offset, not a screen column.
#[derive(Clone, Copy)]
pub struct PictureDraft<'a> {
    pub text: &'a str,
    pub cursor: usize,
    pub anchor: usize,
}

/// A Picture-to-Notes request owns both the registered source and the exact
/// Markdown edit. It cannot authorize opening or writing any Notes file.
pub struct PreparedPictureNote {
    image: PreparedImageCapture,
    request_id: String,
    draft_hash: [u8; 32],
    cursor: usize,
    insertion: String,
}

#[derive(Debug)]
pub enum PictureNoteError {
    Image(ImageWorkspaceError),
    InvalidDraft,
    StaleDraft,
}

impl fmt::Display for PictureNoteError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Image(error) => error.fmt(out),
            Self::InvalidDraft => out.write_str("Place the caret outside code or existing links"),
            Self::StaleDraft => out.write_str("The requesting draft or caret changed"),
        }
    }
}

impl std::error::Error for PictureNoteError {}

impl PreparedPictureNote {
    pub fn prepare(
        store: &Store,
        path: &Path,
        draft: PictureDraft<'_>,
        request_id: &str,
        cancel: &Cancellation,
    ) -> std::result::Result<Self, PictureNoteError> {
        let Ok(ExcerptDraftEdit::Insert { at, text }) =
            plan_excerpt_draft_edit(draft.text, draft.cursor, draft.anchor, request_id)
        else {
            return Err(PictureNoteError::InvalidDraft);
        };
        let image =
            prepare_registered_capture(store, path, cancel).map_err(PictureNoteError::Image)?;
        Ok(Self {
            image,
            request_id: request_id.to_owned(),
            draft_hash: Sha256::digest(draft.text.as_bytes()).into(),
            cursor: at,
            insertion: text,
        })
    }

    pub fn path(&self) -> &Path {
        self.image.path()
    }

    /// Metadata witness for the private viewer launch. The reply still has to
    /// match the full registered fingerprint and oriented frame at commit.
    pub fn source_version_key(&self) -> [u8; METADATA_BYTES] {
        self.image.fingerprint[..METADATA_BYTES]
            .try_into()
            .expect("metadata prefix is fixed length")
    }

    /// The caller additionally pins the Notes window, document and revision.
    /// Verify that ownership again when applying the returned edit on its UI thread.
    pub fn commit(
        self,
        store: &mut Store,
        draft: PictureDraft<'_>,
        source_version: [u8; METADATA_BYTES],
        frame: ImageFrame,
        selection: ImageSelection,
        cancel: &Cancellation,
    ) -> std::result::Result<ExcerptDraftEdit, PictureNoteError> {
        let draft_hash: [u8; 32] = Sha256::digest(draft.text.as_bytes()).into();
        if draft.cursor != self.cursor
            || draft.anchor != self.cursor
            || draft_hash != self.draft_hash
        {
            return Err(PictureNoteError::StaleDraft);
        }
        capture_registered_selection(
            store,
            &self.image,
            DisplayedImageCapture {
                source_version,
                frame,
                capture: ImageCapture {
                    request_id: &self.request_id,
                    selection,
                    comment: "",
                },
            },
            cancel,
        )
        .map_err(PictureNoteError::Image)?;
        Ok(ExcerptDraftEdit::Insert {
            at: self.cursor,
            text: self.insertion,
        })
    }
}

/// Capture the selection against the already displayed revision.
pub fn capture_selection(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenImage,
    capture: ImageCapture<'_>,
) -> Result<ImageExcerpt> {
    if displayed.space != space {
        return Err(ImageWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ));
    }
    let anchor = ImageAnchor::capture(displayed.frame, capture.selection)
        .ok_or(ImageWorkspaceError::InvalidSelection)?;
    let excerpt = ImageExcerpt {
        id: capture.request_id.to_owned(),
        version: displayed.version,
        anchor,
        comment: capture.comment.to_owned(),
    };
    store.capture_image(space, &excerpt)?;
    Ok(excerpt)
}

/// Reopen an image excerpt in its owning space and recheck the complete source
/// fingerprint. A changed image must be captured again to establish a region.
pub fn reopen_excerpt(
    store: &Store,
    space: SpaceId,
    excerpt: &ImageExcerpt,
    size: PreviewSize,
    cancel: &Cancellation,
) -> Result<ReopenedImageExcerpt> {
    let result = reopen_exact(store, space, excerpt, size, cancel);
    match result {
        Err(ImageWorkspaceError::Unavailable(reason)) => {
            Ok(unavailable(ImageAnchorUnavailable::Source(reason)))
        }
        Err(ImageWorkspaceError::UnsupportedFormat) => Ok(unavailable(
            ImageAnchorUnavailable::Source(SourceUnavailable::Unverified),
        )),
        result => result,
    }
}

fn reopen_exact(
    store: &Store,
    space: SpaceId,
    excerpt: &ImageExcerpt,
    size: PreviewSize,
    cancel: &Cancellation,
) -> Result<ReopenedImageExcerpt> {
    if !excerpt.anchor.is_valid() {
        return Ok(unavailable(ImageAnchorUnavailable::InvalidAnchor));
    }
    let located = store
        .locate_excerpt(&excerpt.id)?
        .filter(|located| {
            located.space == space
                && matches!(&located.excerpt, SavedExcerpt::Image(saved) if saved == excerpt)
        })
        .ok_or_else(unverified)?;
    let captured = store
        .version(excerpt.version)?
        .filter(|version| version.document_id == located.document)
        .ok_or_else(unverified)?;
    let bound = BoundImage::in_space(store, space, &located.document)?;
    if bound.path != located.path {
        return Err(unverified());
    }
    let image = bound.read(cancel)?;
    let verify_membership = || -> Result<()> {
        if store.locate_excerpt(&excerpt.id)?.as_ref() != Some(&located)
            || !store.roots(space)?.contains(&bound.root)
        {
            return Err(unverified());
        }
        image.pinned.verify(cancel)?;
        Ok(())
    };
    let unchanged = image.fingerprint == captured.fingerprint.as_slice()
        || (bound.path != captured.captured_path
            && same_fingerprinted_bytes(&image.fingerprint, &captured.fingerprint));
    if !unchanged {
        verify_membership()?;
        return Ok(ReopenedImageExcerpt {
            resolution: ImageResolution::VersionChanged,
            source: None,
        });
    }
    let (frame, raster) = image.decode(size, cancel)?;
    verify_membership()?;
    if frame != excerpt.anchor.frame() {
        return Ok(unavailable(ImageAnchorUnavailable::FrameMismatch));
    }
    Ok(ReopenedImageExcerpt {
        resolution: ImageResolution::Exact(excerpt.anchor.selection()),
        source: Some(OpenImage {
            space,
            document_id: located.document,
            path: bound.path,
            version: excerpt.version,
            frame,
            raster,
        }),
    })
}

fn unavailable(reason: ImageAnchorUnavailable) -> ReopenedImageExcerpt {
    ReopenedImageExcerpt {
        resolution: ImageResolution::Unavailable(reason),
        source: None,
    }
}

fn format(path: &Path) -> Option<PreviewFormat> {
    let extension = path.extension()?;
    if extension.eq_ignore_ascii_case("png") {
        Some(PreviewFormat::Png)
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        Some(PreviewFormat::Jpeg)
    } else {
        None
    }
}

struct BoundImage {
    path: PathBuf,
    root: Root,
    source_key: Vec<u8>,
}

impl BoundImage {
    fn in_space(store: &Store, space: SpaceId, document: &str) -> Result<Self> {
        let (path, source_key) = store
            .document_binding(space, document)?
            .ok_or_else(unverified)?;
        let root = store
            .roots(space)?
            .into_iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
            .ok_or_else(unverified)?;
        Ok(Self {
            path,
            root,
            source_key,
        })
    }

    fn read(&self, cancel: &Cancellation) -> Result<VerifiedOriginal<'_>> {
        let relative = self
            .path
            .strip_prefix(&self.root.path)
            .map_err(|_| unverified())?;
        let (identity_key, fallback) = split_source_key(&self.source_key).ok_or_else(unverified)?;
        let binding = Binding::Saved {
            identity_key,
            version_key: fallback.map(|key| &key[..METADATA_BYTES]),
        };
        let image =
            VerifiedOriginal::read(&self.root, relative, binding, cancel).map_err(|error| {
                if fallback.is_some()
                    && matches!(
                        error,
                        ImageWorkspaceError::Unavailable(SourceUnavailable::Replaced)
                    )
                {
                    unverified()
                } else {
                    error
                }
            })?;
        if image.source_key != self.source_key {
            return Err(unverified());
        }
        Ok(image)
    }
}

struct VerifiedOriginal<'a> {
    root: &'a Root,
    relative: &'a Path,
    pinned: PinnedFile<'a>,
    bytes: Vec<u8>,
    format: PreviewFormat,
    fingerprint: [u8; FINGERPRINT_BYTES],
    source_key: Vec<u8>,
}

impl<'a> VerifiedOriginal<'a> {
    fn read(
        root: &'a Root,
        relative: &'a Path,
        binding: Binding<'_>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        let format = format(relative).ok_or(ImageWorkspaceError::UnsupportedFormat)?;
        let expected = local_source::root_identity(&root.path).map_err(|error| match error {
            LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
                ImageWorkspaceError::Unavailable(SourceUnavailable::Offline)
            }
            error => error.into(),
        })?;
        if expected.key_bytes() != root.identity.as_slice() {
            return Err(ImageWorkspaceError::Unavailable(
                SourceUnavailable::Replaced,
            ));
        }
        let pinned = local_source::pin(
            &root.path,
            expected,
            relative,
            Some(binding),
            IMAGE_PREVIEW_BYTE_LIMIT,
            cancel,
        )?;
        let bytes = pinned.read_bytes(IMAGE_PREVIEW_BYTE_LIMIT, cancel)?;
        let fingerprint = source_fingerprint(pinned.version(), Sha256::digest(&bytes).into());
        let source_key = source_key(pinned.identity(), &fingerprint);
        Ok(Self {
            root,
            relative,
            pinned,
            bytes,
            format,
            fingerprint,
            source_key,
        })
    }

    fn decode(
        &self,
        size: PreviewSize,
        cancel: &Cancellation,
    ) -> Result<(ImageFrame, ImagePreview)> {
        let rendered = decode_preview_image(&self.bytes, self.format, size, cancel)
            .map_err(ImageWorkspaceError::Decode)?;
        let frame = ImageFrame::new(rendered.source_width, rendered.source_height)
            .ok_or(ImageWorkspaceError::Decode(PreviewError::ImageLimit))?;
        self.pinned.verify(cancel)?;
        Ok((frame, rendered.image))
    }

    fn observation(&self) -> FileObservation<'_> {
        FileObservation {
            root_path: &self.root.path,
            root_identity: &self.root.identity,
            relative_path: self.relative,
            source_identity: &self.source_key,
            version_fingerprint: &self.fingerprint,
            notes_id: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{image_anchors::ImageRegion, markdown, text_workspace};
    use std::{
        ffi::OsStr,
        fs,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
    };

    const JPEG: &[u8] =
        include_bytes!("../../jwm_content_image/tests/fixtures/preview-oriented-quadrants.jpg");
    const REGION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const WHOLE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("jwm-image-{}", markdown::new_id().unwrap()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn identity(path: &Path) -> FileIdentity {
        let metadata = fs::metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn region() -> ImageSelection {
        ImageSelection::Region(ImageRegion::new(4, 8, 12, 16).unwrap())
    }

    #[test]
    fn standalone_capture_pins_the_registered_frame_and_never_rebinds() {
        let fixture = Fixture::new();
        let root = fixture.0.join("source");
        fs::create_dir(&root).unwrap();
        let name = Path::new("study.jpg");
        let path = root.join(name);
        fs::write(&path, JPEG).unwrap();
        let mut store = Store::at(&fixture.0.join("profile")).unwrap();
        let space = store.create_space("Calibration").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let cancel = Cancellation::default();
        assert!(prepare_registered_capture(&store, &path, &cancel).is_err());
        assert!(store.documents(space, None).unwrap().is_empty());
        let original = register_expected_image(
            &mut store,
            space,
            &root,
            name,
            identity(&path),
            CollectImage {
                collection: None,
                size: PreviewSize::Fit {
                    width: 16,
                    height: 16,
                },
            },
            &cancel,
        )
        .unwrap();
        let prepared = prepare_registered_capture(&store, &path, &cancel).unwrap();
        assert_eq!(prepared.path(), path);
        assert_eq!(prepared.version(), original.version());
        let displayed_version = prepared
            .bound
            .read(&cancel)
            .unwrap()
            .pinned
            .version()
            .cache_key_bytes();
        let frame = ImageFrame::new(32, 64).unwrap();
        let request = |id| DisplayedImageCapture {
            source_version: displayed_version,
            frame,
            capture: ImageCapture {
                request_id: id,
                selection: region(),
                comment: "",
            },
        };

        let mut wrong = request(REGION);
        wrong.frame = ImageFrame::new(64, 32).unwrap();
        assert!(capture_registered_selection(&mut store, &prepared, wrong, &cancel).is_err());
        let mut wrong = request(REGION);
        wrong.source_version[0] ^= 1;
        assert!(capture_registered_selection(&mut store, &prepared, wrong, &cancel).is_err());
        let mut wrong = request(REGION);
        wrong.capture.selection = ImageSelection::Region(ImageRegion::new(4, 8, 33, 16).unwrap());
        assert!(matches!(
            capture_registered_selection(&mut store, &prepared, wrong, &cancel),
            Err(ImageWorkspaceError::InvalidSelection)
        ));
        assert!(
            store
                .image_excerpts(space, original.document_id())
                .unwrap()
                .is_empty()
        );

        let record =
            capture_registered_selection(&mut store, &prepared, request(REGION), &cancel).unwrap();
        assert_eq!(record.version, original.version());
        assert_eq!(
            record.anchor,
            ImageAnchor::capture(frame, region()).unwrap()
        );
        assert_eq!(
            capture_registered_selection(&mut store, &prepared, request(REGION), &cancel).unwrap(),
            record
        );
        assert_eq!(
            store
                .image_excerpts(space, original.document_id())
                .unwrap()
                .as_slice(),
            std::slice::from_ref(&record)
        );

        store.revoke_root(space, &root).unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        assert!(
            capture_registered_selection(&mut store, &prepared, request(WHOLE), &cancel).is_err()
        );
        let mut after_aba = record.clone();
        after_aba.id = WHOLE.into();
        assert!(matches!(
            store.capture_image_authorized(space, &after_aba, prepared.root_revision),
            Err(StoreError::RootNotAuthorized)
        ));

        let current = prepare_registered_capture(&store, &path, &cancel).unwrap();
        let mut edited = JPEG.to_vec();
        edited[0] ^= 1;
        fs::write(&path, edited).unwrap();
        assert!(
            capture_registered_selection(&mut store, &current, request(WHOLE), &cancel).is_err()
        );
        assert!(prepare_registered_capture(&store, &path, &cancel).is_err());
        fs::rename(&path, fixture.0.join("original.jpg")).unwrap();
        fs::write(&path, JPEG).unwrap();
        assert!(
            capture_registered_selection(&mut store, &current, request(WHOLE), &cancel).is_err()
        );
        assert!(prepare_registered_capture(&store, &path, &cancel).is_err());
        assert_eq!(
            store.image_excerpts(space, original.document_id()).unwrap(),
            [record]
        );
    }

    #[test]
    fn picture_note_checks_draft_before_committing_exact_crop_and_reference() {
        let fixture = Fixture::new();
        let root = fixture.0.join("source");
        fs::create_dir(&root).unwrap();
        let name = Path::new("study.jpg");
        let path = root.join(name);
        fs::write(&path, JPEG).unwrap();
        let profile = fixture.0.join("profile");
        let mut store = Store::at(&profile).unwrap();
        let space = store.create_space("Study").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let cancel = Cancellation::default();
        let original = register_expected_image(
            &mut store,
            space,
            &root,
            name,
            identity(&path),
            CollectImage {
                collection: None,
                size: PreviewSize::Fit {
                    width: 16,
                    height: 16,
                },
            },
            &cancel,
        )
        .unwrap();
        let draft = PictureDraft {
            text: "看图： \n",
            cursor: "看图： ".len(),
            anchor: "看图： ".len(),
        };
        let source_version =
            jwm_content_core::FileVersion::from(&fs::metadata(&path).unwrap()).cache_key_bytes();
        let frame = ImageFrame::new(32, 64).unwrap();

        for invalid in [
            PictureDraft { anchor: 0, ..draft },
            PictureDraft {
                text: "```\ninside\n```\n",
                cursor: 4,
                anchor: 4,
            },
        ] {
            assert!(matches!(
                PreparedPictureNote::prepare(&store, &path, invalid, REGION, &cancel),
                Err(PictureNoteError::InvalidDraft)
            ));
        }
        for stale in [
            PictureDraft {
                text: "新草稿 ",
                ..draft
            },
            PictureDraft {
                cursor: 0,
                anchor: 0,
                ..draft
            },
        ] {
            let request =
                PreparedPictureNote::prepare(&store, &path, draft, REGION, &cancel).unwrap();
            assert!(matches!(
                request.commit(&mut store, stale, source_version, frame, region(), &cancel),
                Err(PictureNoteError::StaleDraft)
            ));
        }
        assert!(
            store
                .image_excerpts(space, original.document_id())
                .unwrap()
                .is_empty()
        );

        let request = PreparedPictureNote::prepare(&store, &path, draft, REGION, &cancel).unwrap();
        assert_eq!(request.path(), path);
        let ExcerptDraftEdit::Insert { at, text } = request
            .commit(&mut store, draft, source_version, frame, region(), &cancel)
            .unwrap()
        else {
            panic!("expected image reference insertion");
        };
        assert_eq!(at, draft.cursor);
        assert_eq!(
            text,
            jwm_markdown::references::excerpt_reference(REGION).unwrap()
        );
        let records = store.image_excerpts(space, original.document_id()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].id, REGION);
        assert_eq!(records[0].version, original.version());
        assert_eq!(records[0].anchor.selection(), region());

        // Reload the Markdown and database, and follow the emitted citation,
        // not a separately supplied excerpt ID or a path cached by the picker.
        let note = fixture.0.join("notes.md");
        let mut saved = draft.text.to_owned();
        saved.insert_str(at, &text);
        fs::write(&note, &saved).unwrap();
        drop(store);
        let store = Store::at(&profile).unwrap();
        let saved = fs::read_to_string(&note).unwrap();
        let links = jwm_markdown::references::links(&saved);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].kind, jwm_markdown::references::Kind::Excerpt);
        assert_eq!(links[0].range, at..at + text.len());
        let located = store.locate_excerpt(links[0].id).unwrap().unwrap();
        assert_eq!(located.space, space);
        assert_eq!(located.path, path);
        let SavedExcerpt::Image(excerpt) = located.excerpt else {
            panic!("the citation must route to its saved image selection");
        };
        assert_eq!(excerpt, records[0]);
        let reopened = reopen_excerpt(
            &store,
            located.space,
            &excerpt,
            PreviewSize::Original,
            &cancel,
        )
        .unwrap();
        assert_eq!(reopened.resolution, ImageResolution::Exact(region()));
        let source = reopened.source.unwrap();
        assert_eq!(source.frame(), frame);
        assert_eq!(source.version(), original.version());
        assert!(source.raster().rgba[(12 * 32 + 8) * 4 + 2] > 240);

        fs::rename(&path, fixture.0.join("held-original.jpg")).unwrap();
        fs::write(&path, JPEG).unwrap();
        let replacement = reopen_excerpt(
            &store,
            located.space,
            &excerpt,
            PreviewSize::Original,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            replacement.resolution,
            ImageResolution::Unavailable(ImageAnchorUnavailable::Source(
                SourceUnavailable::Replaced
            ))
        );
        assert!(replacement.source.is_none());
    }

    #[test]
    fn image_capture_retains_selection_in_oriented_full_frame_across_profile_reopen() {
        let fixture = Fixture::new();
        let root = fixture.0.join("source");
        fs::create_dir(&root).unwrap();
        let name = Path::new(OsStr::from_bytes(b"study-\x80.JPEG"));
        let path = root.join(name);
        fs::write(&path, JPEG).unwrap();
        let profile = fixture.0.join("profile");
        let mut store = Store::at(&profile).unwrap();
        let space = store.create_space("Microscope calibration").unwrap();
        let collection = store.create_collection(space, "Comparison").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let cancel = Cancellation::default();
        let original = register_expected_image(
            &mut store,
            space,
            &root,
            name,
            identity(&path),
            CollectImage {
                collection: Some(collection),
                size: PreviewSize::Fit {
                    width: 8,
                    height: 13,
                },
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(original.path(), path);
        assert_eq!(original.frame().dimensions(), (32, 64));
        assert_eq!((original.raster().width, original.raster().height), (6, 13));
        let rendered_blue = (2 * 6 + 1) * 4;
        assert!(original.raster().rgba[rendered_blue + 2] > 240);
        assert_eq!(
            store.documents(space, Some(collection)).unwrap()[0].id,
            original.document_id()
        );
        let capture = |id, selection| ImageCapture {
            request_id: id,
            selection,
            comment: "Control",
        };
        let selected =
            capture_selection(&mut store, space, &original, capture(REGION, region())).unwrap();
        let repeated =
            capture_selection(&mut store, space, &original, capture(REGION, region())).unwrap();
        assert_eq!(repeated, selected);
        assert!(matches!(
            capture_selection(
                &mut store,
                space,
                &original,
                capture(REGION, ImageSelection::Whole)
            ),
            Err(ImageWorkspaceError::Store(StoreError::RequestConflict))
        ));
        let outside = ImageSelection::Region(ImageRegion::new(0, 0, 33, 40).unwrap());
        assert!(matches!(
            capture_selection(&mut store, space, &original, capture(WHOLE, outside)),
            Err(ImageWorkspaceError::InvalidSelection)
        ));
        let whole = capture_selection(
            &mut store,
            space,
            &original,
            capture(WHOLE, ImageSelection::Whole),
        )
        .unwrap();
        drop(store);

        let store = Store::at(&profile).unwrap();
        assert_eq!(
            store.image_excerpts(space, original.document_id()).unwrap(),
            [selected.clone(), whole.clone()]
        );
        assert!(
            store
                .excerpts(space, original.document_id())
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .pdf_excerpts(space, original.document_id())
                .unwrap()
                .is_empty()
        );
        let located = store.locate_excerpt(REGION).unwrap().unwrap();
        assert_eq!(located.space, space);
        assert_eq!(located.path, path);
        assert_eq!(located.excerpt, SavedExcerpt::Image(selected.clone()));
        for (excerpt, selection) in [(&selected, region()), (&whole, ImageSelection::Whole)] {
            let reopened =
                reopen_excerpt(&store, space, excerpt, PreviewSize::Original, &cancel).unwrap();
            assert_eq!(reopened.resolution, ImageResolution::Exact(selection));
            let reopened = reopened.source.unwrap();
            assert_eq!(reopened.version(), original.version());
            assert_eq!(reopened.frame(), original.frame());
            let (width, height) = reopened.frame().dimensions();
            assert_eq!(
                (reopened.raster().width, reopened.raster().height),
                (width, height)
            );
            let blue_in_selection = ((12 * width + 8) * 4) as usize;
            assert!(reopened.raster().rgba[blue_in_selection + 2] > 240);
        }
    }

    #[test]
    fn image_excerpt_never_rebinds_across_space_revision_or_replacement() {
        let fixture = Fixture::new();
        let root = fixture.0.join("images");
        fs::create_dir(&root).unwrap();
        let relative = Path::new("evidence.jpg");
        let path = root.join(relative);
        fs::write(&path, JPEG).unwrap();
        let mut store = Store::at(&fixture.0.join("profile")).unwrap();
        let space = store.create_space("Original experiment").unwrap();
        let other = store.create_space("Other experiment").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        text_workspace::attach_root(&mut store, other, &root).unwrap();
        let cancel = Cancellation::default();
        let expected = identity(&path);
        let collect = |store: &mut Store, space| {
            register_expected_image(
                store,
                space,
                &root,
                relative,
                expected,
                CollectImage {
                    collection: None,
                    size: PreviewSize::Original,
                },
                &cancel,
            )
            .unwrap()
        };
        let original = collect(&mut store, space);
        assert_eq!(
            collect(&mut store, other).document_id(),
            original.document_id()
        );
        let excerpt = capture_selection(
            &mut store,
            space,
            &original,
            ImageCapture {
                request_id: REGION,
                selection: region(),
                comment: "Original orientation",
            },
        )
        .unwrap();
        let wrong_scope =
            reopen_excerpt(&store, other, &excerpt, PreviewSize::Original, &cancel).unwrap();
        assert_eq!(
            wrong_scope.resolution,
            ImageResolution::Unavailable(ImageAnchorUnavailable::Source(
                SourceUnavailable::Unverified
            ))
        );
        assert!(wrong_scope.source.is_none());
        let (_, key) = store
            .document_binding(space, original.document_id())
            .unwrap()
            .unwrap();
        let has_birth_time = split_source_key(&key).unwrap().1.is_none();

        let mut revised = JPEG.to_vec();
        let orientation = revised
            .windows(12)
            .position(|entry| entry == [1, 18, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0])
            .unwrap();
        revised[orientation + 9] = 1;
        fs::write(&path, revised).unwrap();
        assert_eq!(identity(&path), expected);
        let changed =
            reopen_excerpt(&store, space, &excerpt, PreviewSize::Original, &cancel).unwrap();
        assert_eq!(
            changed.resolution,
            if has_birth_time {
                ImageResolution::VersionChanged
            } else {
                ImageResolution::Unavailable(ImageAnchorUnavailable::Source(
                    SourceUnavailable::Unverified,
                ))
            }
        );
        assert!(changed.source.is_none());
        if has_birth_time {
            let updated = open_image(
                &mut store,
                space,
                original.document_id(),
                PreviewSize::Original,
                &cancel,
            )
            .unwrap();
            assert_eq!(updated.frame().dimensions(), (64, 32));
            assert_ne!(updated.version(), original.version());
        }

        fs::rename(&path, fixture.0.join("retained.jpg")).unwrap();
        fs::write(&path, JPEG).unwrap();
        assert_ne!(identity(&path), expected);
        let replaced =
            reopen_excerpt(&store, space, &excerpt, PreviewSize::Original, &cancel).unwrap();
        assert!(matches!(
            replaced.resolution,
            ImageResolution::Unavailable(ImageAnchorUnavailable::Source(
                SourceUnavailable::Replaced | SourceUnavailable::Unverified
            ))
        ));
        assert!(replaced.source.is_none());
        assert_eq!(
            store.image_excerpts(space, original.document_id()).unwrap(),
            [excerpt]
        );
    }
}
