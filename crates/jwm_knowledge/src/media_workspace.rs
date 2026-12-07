//! Exact local media inputs and saved time anchors. Decoders run outside this
//! module and report a seekable timeline measured from the returned descriptor.

use crate::{
    anchors::SourceUnavailable,
    local_source::{self, Binding, LocalIdentity, LocalSourceError, METADATA_BYTES, PinnedFile},
    media_anchors::{MediaAnchor, MediaSelection, MediaTimeline, MediaTracks},
    store::{
        CollectionId, FileObservation, MediaExcerpt, Root, SavedExcerpt, SpaceId, Store,
        StoreError, VersionId,
    },
};
use jwm_content_core::FileVersion;
use jwm_file_core::{Cancellation, FileIdentity};
use std::{
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
};

const VERSION_DOMAIN: &[u8; 8] = b"JWM-MED\x01";
const WITNESS_BYTES: usize = VERSION_DOMAIN.len() + METADATA_BYTES;

/// The saved media fingerprint is a local filesystem version witness: domain,
/// device, inode, length, mtime and ctime, preserving nanoseconds. It makes no
/// byte-content claim and requires no read of even a multi-gigabyte source.
/// Source binding also checks the root/member identities, with birth time where
/// available. Missing birth time allows only the identical version witness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MediaVersion([u8; WITNESS_BYTES]);

impl MediaVersion {
    fn observe(version: FileVersion) -> Self {
        let mut witness = [0; WITNESS_BYTES];
        witness[..VERSION_DOMAIN.len()].copy_from_slice(VERSION_DOMAIN);
        witness[VERSION_DOMAIN.len()..].copy_from_slice(&version.cache_key_bytes());
        Self(witness)
    }

    fn parse(witness: &[u8]) -> Option<Self> {
        let witness: [u8; WITNESS_BYTES] = witness.try_into().ok()?;
        witness.starts_with(VERSION_DOMAIN).then_some(Self(witness))
    }

    fn source_key(&self, identity: LocalIdentity) -> Vec<u8> {
        let mut key = identity.key_bytes().to_vec();
        if identity.birth_time.is_none() {
            key.extend_from_slice(&self.0);
        }
        key
    }
}

/// Recover a plain identity and the exact `FileVersion` bytes required for a
/// filesystem without birth time. The caller still verifies the saved source.
pub(crate) fn split_media_source_key(encoded: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let (identity, suffix) = encoded.split_at_checked(LocalIdentity::KEY_BYTES)?;
    if suffix.is_empty() {
        return Some((identity, None));
    }
    let metadata = suffix.strip_prefix(VERSION_DOMAIN)?;
    (metadata.len() == METADATA_BYTES).then_some((identity, Some(metadata)))
}

#[derive(Debug)]
pub enum MediaWorkspaceError {
    Store(StoreError),
    Source(LocalSourceError),
    Unavailable(SourceUnavailable),
    UnsupportedFormat,
    VersionChanged,
    InvalidSelection,
}

impl fmt::Display for MediaWorkspaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(out),
            Self::Source(error) => error.fmt(out),
            Self::Unavailable(reason) => out.write_str(match reason {
                SourceUnavailable::Missing => "The media source file is missing",
                SourceUnavailable::Offline => "The media source root is unavailable",
                SourceUnavailable::Replaced => "The media source file or root was replaced",
                SourceUnavailable::IdentityConflict => {
                    "The media source conflicts with a saved source"
                }
                SourceUnavailable::Unverified => {
                    "The media source could not be verified in this space"
                }
            }),
            Self::UnsupportedFormat => {
                out.write_str("Select a supported local audio or video file")
            }
            Self::VersionChanged => {
                out.write_str("The media has changed since this version was opened")
            }
            Self::InvalidSelection => {
                out.write_str("Select a valid timestamp or range on the media timeline")
            }
        }
    }
}

impl std::error::Error for MediaWorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Source(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LocalSourceError> for MediaWorkspaceError {
    fn from(error: LocalSourceError) -> Self {
        match error {
            LocalSourceError::Changed | LocalSourceError::NotRegular => {
                Self::Unavailable(SourceUnavailable::Replaced)
            }
            LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
                Self::Unavailable(SourceUnavailable::Missing)
            }
            LocalSourceError::Io(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ELOOP | libc::EXDEV | libc::ENOTDIR)
                ) =>
            {
                Self::Unavailable(SourceUnavailable::Replaced)
            }
            LocalSourceError::Io(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                unverified()
            }
            other => Self::Source(other),
        }
    }
}

impl From<StoreError> for MediaWorkspaceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::RootNotAuthorized => unverified(),
            StoreError::SourceChanged => Self::Unavailable(SourceUnavailable::Replaced),
            StoreError::NotesIdConflict => Self::Unavailable(SourceUnavailable::IdentityConflict),
            other => Self::Store(other),
        }
    }
}

type Result<T> = std::result::Result<T, MediaWorkspaceError>;

/// A local revision suitable for obtaining a checked decoder input. This
/// snapshot holds no open descriptors while it is sitting in the workspace.
#[derive(Clone, Debug)]
pub struct OpenMedia {
    space: SpaceId,
    document_id: String,
    version: VersionId,
    bound: BoundMedia,
    witness: MediaVersion,
    capture_root_revision: Option<i64>,
}

impl OpenMedia {
    pub fn path(&self) -> &Path {
        &self.bound.path
    }

    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    pub fn version(&self) -> VersionId {
        self.version
    }

    /// The original version witness for a player receiving `playback_input`.
    pub fn playback_version_key(&self) -> [u8; METADATA_BYTES] {
        *self
            .witness
            .0
            .last_chunk()
            .expect("media witness contains a complete file version")
    }

    /// Supply this descriptor to the decoder without opening the displayed path.
    /// Call on a worker immediately before handoff. The descriptor preserves
    /// the inode across renames; it cannot freeze later in-place writes.
    pub fn playback_input(&self, store: &Store, cancel: &Cancellation) -> Result<File> {
        let verify_capture_grant = || {
            if let Some(expected) = self.capture_root_revision
                && store.root_authorization(self.space)?.0 != expected
            {
                return Err(MediaWorkspaceError::Store(StoreError::RootNotAuthorized));
            }
            Ok(())
        };
        verify_capture_grant()?;
        self.bound
            .verify_membership(store, self.space, &self.document_id)?;
        let pinned = self.bound.pin(cancel)?;
        let input = pinned.clone_input().map_err(LocalSourceError::from)?;
        self.verify_pinned(store, &pinned, cancel)?;
        verify_capture_grant()?;
        Ok(input)
    }

    fn verify_pinned(
        &self,
        store: &Store,
        pinned: &PinnedFile<'_>,
        cancel: &Cancellation,
    ) -> Result<()> {
        self.bound
            .verify_membership(store, self.space, &self.document_id)?;
        if !store.version(self.version)?.is_some_and(|version| {
            version.document_id == self.document_id && version.fingerprint == self.witness.0
        }) {
            return Err(unverified());
        }
        if MediaVersion::observe(pinned.version()) != self.witness {
            return Err(MediaWorkspaceError::VersionChanged);
        }
        pinned.verify(cancel)?;
        Ok(())
    }
}

pub struct MediaCapture<'a> {
    pub request_id: &'a str,
    /// Observed by the decoder of `OpenMedia::playback_input` after checking seekability.
    pub timeline: MediaTimeline,
    pub selection: MediaSelection,
    /// Embedded track ordinals from the same decoder instance.
    pub tracks: MediaTracks,
    pub comment: &'a str,
}

/// Measured from the same open player generation. This witness binds the
/// measurement to source metadata; it does not grant access to any document.
pub struct PlaybackRangeCapture<'a> {
    pub request_id: &'a str,
    pub source_version: [u8; METADATA_BYTES],
    pub anchor: MediaAnchor,
    pub comment: &'a str,
}

#[derive(Debug)]
pub enum ReopenedMediaExcerpt {
    Exact {
        source: Box<OpenMedia>,
        anchor: MediaAnchor,
    },
    VersionChanged,
    Unavailable(SourceUnavailable),
    InvalidAnchor,
}

/// File types that can be offered to the media reader. A known extension alone
/// does not establish a decodable or seekable stream.
pub fn supports_media(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "mp4", "mkv", "mov", "webm", "avi", "mpeg", "mpg", "m4v", "ts", "mp3", "flac", "ogg",
        "opus", "m4a", "wav", "aac",
    ];
    path.extension().is_some_and(|extension| {
        EXTENSIONS
            .iter()
            .any(|kind| extension.eq_ignore_ascii_case(kind))
    })
}

pub fn register_expected_media(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: FileIdentity,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenMedia> {
    let root = store
        .roots(space)?
        .into_iter()
        .find(|saved| saved.path == root)
        .ok_or_else(unverified)?;
    let pinned = pin_source(&root, relative, Binding::Selection(expected), cancel)?;
    let witness = MediaVersion::observe(pinned.version());
    let source_key = witness.source_key(pinned.identity());
    let observation = observe(&root, relative, &source_key, &witness);
    pinned.verify(cancel)?;
    let (document_id, version) = match collection {
        Some(collection) => store.register_file_in_collection(space, collection, observation),
        None => store.register_file(space, observation),
    }?;
    pinned.verify(cancel)?;
    drop(pinned);
    let bound = BoundMedia {
        path: root.path.join(relative),
        root,
        source_key,
    };
    bound.verify_membership(store, space, &document_id)?;
    Ok(OpenMedia {
        space,
        document_id,
        version,
        bound,
        witness,
        capture_root_revision: None,
    })
}

/// Record the current revision of a collected media document for playback.
pub fn open_media(
    store: &mut Store,
    space: SpaceId,
    document_id: &str,
    cancel: &Cancellation,
) -> Result<OpenMedia> {
    let bound = BoundMedia::in_space(store, space, document_id)?;
    let pinned = bound.pin(cancel)?;
    let witness = MediaVersion::observe(pinned.version());
    pinned.verify(cancel)?;
    let version = store.register_document_version(
        space,
        document_id,
        observe(&bound.root, bound.relative()?, &bound.source_key, &witness),
    )?;
    pinned.verify(cancel)?;
    drop(pinned);
    bound.verify_membership(store, space, document_id)?;
    Ok(OpenMedia {
        space,
        document_id: document_id.to_owned(),
        version,
        bound,
        witness,
        capture_root_revision: None,
    })
}

/// Start an explicit capture using only an existing path, scope and version.
pub fn prepare_registered_capture(
    store: &Store,
    path: &Path,
    cancel: &Cancellation,
) -> Result<(SpaceId, OpenMedia)> {
    let (space, document_id) = store.unique_registered_path(path)?.ok_or_else(unverified)?;
    let (revision, roots) = store.root_authorization(space)?;
    let bound = BoundMedia::in_space(store, space, &document_id)?;
    if bound.path != path || !roots.contains(&bound.root) {
        return Err(unverified());
    }
    let pinned = bound.pin(cancel)?;
    let witness = MediaVersion::observe(pinned.version());
    let version = store
        .recorded_capture_version(&document_id, path, &witness.0)?
        .ok_or(MediaWorkspaceError::VersionChanged)?;
    pinned.verify(cancel)?;
    drop(pinned);
    bound.verify_membership(store, space, &document_id)?;
    if store.root_authorization(space)?.0 != revision {
        return Err(StoreError::RootNotAuthorized.into());
    }
    Ok((
        space,
        OpenMedia {
            space,
            document_id,
            version,
            bound,
            witness,
            capture_root_revision: Some(revision),
        },
    ))
}

/// Rebind a player snapshot to an explicitly selected and already registered
/// document version. Neither a guessed display path nor the metadata witness
/// by itself can select a workspace or register a new document or revision.
pub fn bind_capture_source(
    store: &Store,
    space: SpaceId,
    document_id: &str,
    version: VersionId,
    source_version: [u8; METADATA_BYTES],
    cancel: &Cancellation,
) -> Result<OpenMedia> {
    let bound = BoundMedia::in_space(store, space, document_id)?;
    let recorded = store
        .version(version)?
        .filter(|recorded| recorded.document_id == document_id)
        .ok_or_else(unverified)?;
    let witness = MediaVersion::parse(&recorded.fingerprint).ok_or_else(unverified)?;
    if witness.0[VERSION_DOMAIN.len()..] != source_version {
        return Err(MediaWorkspaceError::VersionChanged);
    }
    let pinned = bound.pin(cancel)?;
    bound.verify_membership(store, space, document_id)?;
    pinned.verify(cancel)?;
    if MediaVersion::observe(pinned.version()) != witness {
        return Err(MediaWorkspaceError::VersionChanged);
    }
    drop(pinned);
    Ok(OpenMedia {
        space,
        document_id: document_id.to_owned(),
        version,
        bound,
        witness,
        capture_root_revision: None,
    })
}

pub fn capture_selection(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenMedia,
    capture: MediaCapture<'_>,
    cancel: &Cancellation,
) -> Result<MediaExcerpt> {
    if displayed.space != space {
        return Err(unverified());
    }
    let anchor = MediaAnchor::capture(capture.timeline, capture.selection, capture.tracks)
        .ok_or(MediaWorkspaceError::InvalidSelection)?;
    capture_checked_anchor(
        store,
        space,
        displayed,
        anchor,
        capture.request_id,
        capture.comment,
        cancel,
    )
}

fn capture_checked_anchor(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenMedia,
    anchor: MediaAnchor,
    request_id: &str,
    comment: &str,
    cancel: &Cancellation,
) -> Result<MediaExcerpt> {
    let (root_revision, roots) = store.root_authorization(space)?;
    if displayed
        .capture_root_revision
        .is_some_and(|wanted| wanted != root_revision)
        || !roots.contains(&displayed.bound.root)
    {
        return Err(unverified());
    }
    displayed
        .bound
        .verify_membership(store, space, &displayed.document_id)?;
    let pinned = displayed.bound.pin(cancel)?;
    displayed.verify_pinned(store, &pinned, cancel)?;
    let excerpt = MediaExcerpt {
        id: request_id.to_owned(),
        version: displayed.version,
        anchor,
        comment: comment.to_owned(),
    };
    store.capture_media_authorized(space, &excerpt, root_revision)?;
    Ok(excerpt)
}

/// Save an A/B interval reported by the player against a registered document
/// in the selected workspace. No file lookup or registration is done from a
/// display path supplied by the player.
pub fn capture_playback_range(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenMedia,
    capture: PlaybackRangeCapture<'_>,
    cancel: &Cancellation,
) -> Result<MediaExcerpt> {
    if displayed.space != space {
        return Err(unverified());
    }
    if capture.source_version != displayed.playback_version_key() {
        return Err(MediaWorkspaceError::VersionChanged);
    }
    if !capture.anchor.is_valid() || capture.anchor.selection().end_ns().is_none() {
        return Err(MediaWorkspaceError::InvalidSelection);
    }
    capture_checked_anchor(
        store,
        space,
        displayed,
        capture.anchor,
        capture.request_id,
        capture.comment,
        cancel,
    )
}

/// Resolve the saved timestamp against its exact locally witnessed revision.
/// A changed source never receives the old anchor. After loading a returned
/// input, the player should verify seekability and `anchor.matches_timeline`.
pub fn reopen_excerpt(
    store: &Store,
    space: SpaceId,
    excerpt: &MediaExcerpt,
    cancel: &Cancellation,
) -> Result<ReopenedMediaExcerpt> {
    if !excerpt.anchor.is_valid() {
        return Ok(ReopenedMediaExcerpt::InvalidAnchor);
    }
    match reopen_exact(store, space, excerpt, cancel) {
        Err(MediaWorkspaceError::Unavailable(reason)) => {
            Ok(ReopenedMediaExcerpt::Unavailable(reason))
        }
        Err(MediaWorkspaceError::UnsupportedFormat) => Ok(ReopenedMediaExcerpt::Unavailable(
            SourceUnavailable::Unverified,
        )),
        result => result,
    }
}

fn reopen_exact(
    store: &Store,
    space: SpaceId,
    excerpt: &MediaExcerpt,
    cancel: &Cancellation,
) -> Result<ReopenedMediaExcerpt> {
    let located = store
        .locate_excerpt(&excerpt.id)?
        .filter(|located| {
            located.space == space
                && matches!(&located.excerpt, SavedExcerpt::Media(saved) if saved == excerpt)
        })
        .ok_or_else(unverified)?;
    let version = store
        .version(excerpt.version)?
        .filter(|version| version.document_id == located.document)
        .ok_or_else(unverified)?;
    let captured = MediaVersion::parse(&version.fingerprint).ok_or_else(unverified)?;
    let bound = BoundMedia::in_space(store, space, &located.document)?;
    if bound.path != located.path {
        return Err(unverified());
    }
    let pinned = bound.pin(cancel)?;
    bound.verify_membership(store, space, &located.document)?;
    if store.locate_excerpt(&excerpt.id)?.as_ref() != Some(&located) {
        return Err(unverified());
    }
    pinned.verify(cancel)?;
    if MediaVersion::observe(pinned.version()) != captured {
        return Ok(ReopenedMediaExcerpt::VersionChanged);
    }
    drop(pinned);
    Ok(ReopenedMediaExcerpt::Exact {
        source: Box::new(OpenMedia {
            space,
            document_id: located.document,
            version: excerpt.version,
            bound,
            witness: captured,
            capture_root_revision: None,
        }),
        anchor: excerpt.anchor,
    })
}

fn unverified() -> MediaWorkspaceError {
    MediaWorkspaceError::Unavailable(SourceUnavailable::Unverified)
}

#[derive(Clone, Debug)]
struct BoundMedia {
    root: Root,
    path: PathBuf,
    source_key: Vec<u8>,
}

impl BoundMedia {
    fn in_space(store: &Store, space: SpaceId, document_id: &str) -> Result<Self> {
        let (path, source_key) = store
            .document_binding(space, document_id)?
            .ok_or_else(unverified)?;
        let root = store
            .roots(space)?
            .into_iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
            .ok_or_else(unverified)?;
        Ok(Self {
            root,
            path,
            source_key,
        })
    }

    fn relative(&self) -> Result<&Path> {
        self.path
            .strip_prefix(&self.root.path)
            .map_err(|_| unverified())
    }

    fn verify_membership(&self, store: &Store, space: SpaceId, document_id: &str) -> Result<()> {
        if !store.roots(space)?.contains(&self.root)
            || !store
                .document_binding(space, document_id)?
                .is_some_and(|(path, key)| path == self.path && key == self.source_key)
        {
            return Err(unverified());
        }
        Ok(())
    }

    fn pin(&self, cancel: &Cancellation) -> Result<PinnedFile<'_>> {
        let (identity_key, fallback) =
            split_media_source_key(&self.source_key).ok_or_else(unverified)?;
        let binding = Binding::Saved {
            identity_key,
            version_key: fallback,
        };
        let pinned =
            pin_source(&self.root, self.relative()?, binding, cancel).map_err(|error| {
                if fallback.is_some()
                    && matches!(
                        error,
                        MediaWorkspaceError::Unavailable(SourceUnavailable::Replaced)
                    )
                {
                    unverified()
                } else {
                    error
                }
            })?;
        if MediaVersion::observe(pinned.version()).source_key(pinned.identity()) != self.source_key
        {
            return Err(unverified());
        }
        Ok(pinned)
    }
}

fn pin_source<'a>(
    root: &'a Root,
    relative: &'a Path,
    binding: Binding<'_>,
    cancel: &Cancellation,
) -> Result<PinnedFile<'a>> {
    if !supports_media(relative) {
        return Err(MediaWorkspaceError::UnsupportedFormat);
    }
    let identity = local_source::root_identity(&root.path).map_err(|error| match error {
        LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            MediaWorkspaceError::Unavailable(SourceUnavailable::Offline)
        }
        other => other.into(),
    })?;
    if identity.key_bytes() != root.identity.as_slice() {
        return Err(MediaWorkspaceError::Unavailable(
            SourceUnavailable::Replaced,
        ));
    }
    Ok(local_source::pin(
        &root.path,
        identity,
        relative,
        Some(binding),
        usize::MAX,
        cancel,
    )?)
}

fn observe<'a>(
    root: &'a Root,
    relative: &'a Path,
    source_key: &'a [u8],
    witness: &'a MediaVersion,
) -> FileObservation<'a> {
    FileObservation {
        root_path: &root.path,
        root_identity: &root.identity,
        relative_path: relative,
        source_identity: source_key,
        version_fingerprint: &witness.0,
        notes_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{markdown, text_workspace};
    use std::{
        ffi::OsStr,
        fs::{self, FileTimes},
        io::{Read, Seek, SeekFrom},
        os::unix::{
            ffi::OsStrExt,
            fs::{FileExt, MetadataExt, symlink},
        },
    };

    const EXCERPT_ID: &str = "0987654321fedcba0987654321fedcba";
    const DURATION_NS: u64 = 2_000_000_000;

    struct Fixture {
        directory: PathBuf,
        root: PathBuf,
        profile: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let directory =
                std::env::temp_dir().join(format!("jwm-media-{}", markdown::new_id().unwrap()));
            fs::create_dir(&directory).unwrap();
            let root = directory.join("source");
            fs::create_dir(&root).unwrap();
            let profile = directory.join("profile");
            Self {
                directory,
                root,
                profile,
            }
        }

        fn store(&self) -> (Store, SpaceId) {
            let mut store = Store::at(&self.profile).unwrap();
            let space = store.create_space("Experiment video").unwrap();
            text_workspace::attach_root(&mut store, space, &self.root).unwrap();
            (store, space)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn wav(sample: u8) -> Vec<u8> {
        // Two seconds of an 8 kHz, unsigned 8-bit, mono PCM signal.
        const FRAMES: u32 = 16_000;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + FRAMES).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8_000u32.to_le_bytes());
        bytes.extend_from_slice(&8_000u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&8u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&FRAMES.to_le_bytes());
        bytes.resize(44 + FRAMES as usize, sample);
        bytes
    }

    fn identity(path: &Path) -> FileIdentity {
        let metadata = fs::metadata(path).unwrap();
        FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn capture_request() -> MediaCapture<'static> {
        MediaCapture {
            request_id: EXCERPT_ID,
            timeline: MediaTimeline::new(DURATION_NS, 1, 0).unwrap(),
            selection: MediaSelection::Range {
                start_ns: 150_123_456,
                end_ns: 1_731_589_432,
            },
            tracks: MediaTracks {
                audio: Some(0),
                subtitles: None,
            },
            comment: "Signal onset and decay",
        }
    }

    #[test]
    fn capture_binding_requires_the_selected_space_document_and_played_revision() {
        let fixture = Fixture::new();
        let (mut store, space) = fixture.store();
        let other = store.create_space("Other").unwrap();
        text_workspace::attach_root(&mut store, other, &fixture.root).unwrap();
        let cancel = Cancellation::default();
        let register = |store: &mut Store, name: &Path| {
            let path = fixture.root.join(name);
            fs::write(&path, wav(18)).unwrap();
            register_expected_media(
                store,
                space,
                &fixture.root,
                name,
                identity(&path),
                None,
                &cancel,
            )
            .unwrap()
        };
        let original = register(&mut store, Path::new("original.wav"));
        let second = register(&mut store, Path::new("same-bytes.wav"));
        let bind = |space, doc: &OpenMedia, version, witness| {
            bind_capture_source(&store, space, doc.document_id(), version, witness, &cancel)
        };
        let witness = original.playback_version_key();
        let opened = bind(space, &original, original.version(), witness).unwrap();
        assert_eq!(opened.path(), original.path());
        assert_eq!(opened.version(), original.version());
        assert_eq!(opened.playback_version_key(), witness);
        assert!(bind(other, &original, original.version(), witness).is_err());
        assert!(bind(space, &second, original.version(), witness).is_err());
        assert!(matches!(
            bind(
                space,
                &original,
                original.version(),
                second.playback_version_key()
            ),
            Err(MediaWorkspaceError::VersionChanged)
        ));

        let original_bytes = fs::read(original.path()).unwrap();
        fs::rename(original.path(), fixture.root.join("kept.wav")).unwrap();
        fs::write(original.path(), original_bytes).unwrap();
        assert!(bind(space, &original, original.version(), witness).is_err());
        assert!(
            store
                .media_excerpts(space, original.document_id())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn notes_capture_requires_an_existing_revision_and_preserves_its_launch_authorization() {
        let fixture = Fixture::new();
        let (mut store, space) = fixture.store();
        let name = Path::new("source.wav");
        let path = fixture.root.join(name);
        fs::write(&path, wav(18)).unwrap();
        let cancel = Cancellation::default();
        assert!(prepare_registered_capture(&store, &path, &cancel).is_err());
        let opened = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        let (claimed_space, prepared) = prepare_registered_capture(&store, &path, &cancel).unwrap();
        assert_eq!(claimed_space, space);
        assert_eq!(prepared.version(), opened.version());
        assert!(prepared.playback_input(&store, &cancel).is_ok());
        store.revoke_root(space, &fixture.root).unwrap();
        text_workspace::attach_root(&mut store, space, &fixture.root).unwrap();
        let raw = capture_request();
        let anchor = MediaAnchor::capture(raw.timeline, raw.selection, raw.tracks).unwrap();
        let result = capture_playback_range(
            &mut store,
            space,
            &prepared,
            PlaybackRangeCapture {
                request_id: raw.request_id,
                source_version: prepared.playback_version_key(),
                anchor,
                comment: "",
            },
            &cancel,
        );
        assert!(matches!(
            result,
            Err(MediaWorkspaceError::Unavailable(_))
                | Err(MediaWorkspaceError::Store(StoreError::RootNotAuthorized))
        ));
        assert!(
            store
                .media_excerpts(space, opened.document_id())
                .unwrap()
                .is_empty()
        );
        let moved = fixture.root.join("old.wav");
        fs::rename(&path, moved).unwrap();
        fs::write(&path, wav(18)).unwrap();
        assert!(prepare_registered_capture(&store, &path, &cancel).is_err());
    }

    #[test]
    fn media_commit_refuses_a_root_revoked_and_reattached_after_capture_check() {
        let fixture = Fixture::new();
        let (mut store, space) = fixture.store();
        let name = Path::new("recording.wav");
        let path = fixture.root.join(name);
        fs::write(&path, wav(18)).unwrap();
        let cancel = Cancellation::default();
        let opened = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        let (before, roots) = store.root_authorization(space).unwrap();
        let raw = capture_request();
        let excerpt = MediaExcerpt {
            id: raw.request_id.to_owned(),
            version: opened.version(),
            anchor: MediaAnchor::capture(raw.timeline, raw.selection, raw.tracks).unwrap(),
            comment: raw.comment.to_owned(),
        };
        store.revoke_root(space, &fixture.root).unwrap();
        text_workspace::attach_root(&mut store, space, &fixture.root).unwrap();
        let (after, current_roots) = store.root_authorization(space).unwrap();
        assert_eq!(roots, current_roots);
        assert_ne!(before, after);
        assert!(matches!(
            store.capture_media_authorized(space, &excerpt, before),
            Err(StoreError::RootNotAuthorized)
        ));
        assert!(
            store
                .media_excerpts(space, opened.document_id())
                .unwrap()
                .is_empty()
        );
        store
            .capture_media_authorized(space, &excerpt, after)
            .unwrap();
        assert_eq!(
            store.media_excerpts(space, opened.document_id()).unwrap(),
            [excerpt]
        );
    }

    #[test]
    fn playback_range_requires_matching_version_and_scope_before_writing() {
        let fixture = Fixture::new();
        let path = fixture.root.join("session.wav");
        let name = Path::new("session.wav");
        fs::write(&path, wav(18)).unwrap();
        let (mut store, space) = fixture.store();
        let other = store.create_space("Other").unwrap();
        text_workspace::attach_root(&mut store, other, &fixture.root).unwrap();
        let cancel = Cancellation::default();
        let open = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        let raw = capture_request();
        let anchor = MediaAnchor::capture(raw.timeline, raw.selection, raw.tracks).unwrap();
        let seek_only = MediaAnchor::capture(
            raw.timeline,
            MediaSelection::Point { at_ns: 150_123_456 },
            raw.tracks,
        )
        .unwrap();
        let witness = open.playback_version_key();
        let request = |source_version, anchor| PlaybackRangeCapture {
            request_id: raw.request_id,
            source_version,
            anchor,
            comment: raw.comment,
        };

        assert!(matches!(
            capture_playback_range(
                &mut store,
                space,
                &open,
                request([0; METADATA_BYTES], anchor),
                &cancel
            ),
            Err(MediaWorkspaceError::VersionChanged)
        ));
        assert!(matches!(
            capture_playback_range(
                &mut store,
                space,
                &open,
                request(witness, seek_only),
                &cancel
            ),
            Err(MediaWorkspaceError::InvalidSelection)
        ));
        assert!(
            capture_playback_range(&mut store, other, &open, request(witness, anchor), &cancel,)
                .is_err()
        );
        assert!(
            store
                .media_excerpts(space, open.document_id())
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .media_excerpts(other, open.document_id())
                .unwrap()
                .is_empty()
        );

        let saved =
            capture_playback_range(&mut store, space, &open, request(witness, anchor), &cancel)
                .unwrap();
        assert_eq!(saved.anchor, anchor);
        assert_eq!(
            capture_playback_range(&mut store, space, &open, request(witness, anchor), &cancel)
                .unwrap(),
            saved,
        );
        let replacement = fixture.root.join("replacement.wav");
        fs::write(&replacement, wav(18)).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(
            capture_playback_range(&mut store, space, &open, request(witness, anchor), &cancel,)
                .is_err()
        );
        assert_eq!(
            store.media_excerpts(space, open.document_id()).unwrap(),
            [saved],
        );
    }

    #[test]
    fn reopens_a_real_wave_capture_using_exact_bytes_and_the_owning_space() {
        let fixture = Fixture::new();
        let name = Path::new(OsStr::from_bytes(b"take-\xff.WAV"));
        let path = fixture.root.join(name);
        let original = wav(17);
        fs::write(&path, &original).unwrap();
        let (mut store, space) = fixture.store();
        let collection = store.create_collection(space, "Signal traces").unwrap();
        let other = store.create_space("Other workspace").unwrap();
        text_workspace::attach_root(&mut store, other, &fixture.root).unwrap();
        let cancel = Cancellation::default();
        let open = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            Some(collection),
            &cancel,
        )
        .unwrap();
        let other_open = register_expected_media(
            &mut store,
            other,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(other_open.document_id(), open.document_id());
        assert_eq!(open.path(), path);
        assert_eq!(
            open_media(&mut store, space, open.document_id(), &cancel)
                .unwrap()
                .version(),
            open.version()
        );
        assert_eq!(store.documents(space, Some(collection)).unwrap().len(), 1);
        let excerpt =
            capture_selection(&mut store, space, &open, capture_request(), &cancel).unwrap();
        assert_eq!(
            capture_selection(&mut store, space, &open, capture_request(), &cancel).unwrap(),
            excerpt
        );
        let document = open.document_id().to_owned();
        drop(store);
        let store = Store::at(&fixture.profile).unwrap();
        assert_eq!(
            store.media_excerpts(space, &document).unwrap(),
            std::slice::from_ref(&excerpt)
        );
        assert!(store.media_excerpts(other, &document).unwrap().is_empty());
        assert!(matches!(
            reopen_excerpt(&store, other, &excerpt, &cancel).unwrap(),
            ReopenedMediaExcerpt::Unavailable(SourceUnavailable::Unverified)
        ));
        let forged = MediaExcerpt {
            comment: "Changed comment".to_owned(),
            ..excerpt.clone()
        };
        assert!(matches!(
            reopen_excerpt(&store, space, &forged, &cancel).unwrap(),
            ReopenedMediaExcerpt::Unavailable(SourceUnavailable::Unverified)
        ));
        let ReopenedMediaExcerpt::Exact { source, anchor } =
            reopen_excerpt(&store, space, &excerpt, &cancel).unwrap()
        else {
            panic!("the unchanged WAV must reopen")
        };
        assert_eq!(anchor, excerpt.anchor);
        assert!(anchor.matches_timeline(MediaTimeline::new(DURATION_NS, 1, 0).unwrap()));
        let mut descriptor = source.playback_input(&store, &cancel).unwrap();
        let mut bytes = Vec::new();
        descriptor.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, original);
        // A consumer with an already handed-off input retains the original
        // inode, while a later handoff cannot use the new path occupant.
        let moved = fixture.root.join("original.wav");
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, wav(33)).unwrap();
        descriptor.seek(SeekFrom::Start(44)).unwrap();
        let mut first_sample = [0];
        descriptor.read_exact(&mut first_sample).unwrap();
        assert_eq!(first_sample, [17]);
        assert!(source.playback_input(&store, &cancel).is_err());
        assert!(matches!(
            reopen_excerpt(&store, space, &excerpt, &cancel).unwrap(),
            ReopenedMediaExcerpt::Unavailable(_)
        ));
        fs::remove_file(&path).unwrap();
        symlink(moved, path).unwrap();
        assert!(matches!(
            reopen_excerpt(&store, space, &excerpt, &cancel).unwrap(),
            ReopenedMediaExcerpt::Unavailable(_)
        ));
    }

    #[test]
    fn rejects_late_edits_even_with_restored_mtime_and_retains_the_anchor() {
        let fixture = Fixture::new();
        let name = Path::new("revised.wav");
        let path = fixture.root.join(name);
        fs::write(&path, wav(17)).unwrap();
        let (mut store, space) = fixture.store();
        let cancel = Cancellation::default();
        let open = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        let excerpt =
            capture_selection(&mut store, space, &open, capture_request(), &cancel).unwrap();
        let before = fs::metadata(&path).unwrap();
        let writer = File::options().write(true).open(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        writer.write_at(&[40], 44).unwrap();
        writer
            .set_times(FileTimes::new().set_modified(before.modified().unwrap()))
            .unwrap();
        let after = fs::metadata(&path).unwrap();
        assert_eq!(before.ino(), after.ino());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert_ne!(FileVersion::from(&before), FileVersion::from(&after));
        assert!(open.playback_input(&store, &cancel).is_err());
        assert!(capture_selection(&mut store, space, &open, capture_request(), &cancel).is_err());
        let reopened = reopen_excerpt(&store, space, &excerpt, &cancel).unwrap();
        if open.bound.source_key.len() == LocalIdentity::KEY_BYTES {
            assert!(matches!(reopened, ReopenedMediaExcerpt::VersionChanged));
            assert_ne!(
                open_media(&mut store, space, open.document_id(), &cancel)
                    .unwrap()
                    .version(),
                open.version()
            );
        } else {
            assert!(matches!(
                reopened,
                ReopenedMediaExcerpt::Unavailable(SourceUnavailable::Unverified)
            ));
        }
        assert_eq!(
            store.media_excerpts(space, open.document_id()).unwrap(),
            std::slice::from_ref(&excerpt)
        );
        store.revoke_root(space, &fixture.root).unwrap();
        assert!(matches!(
            reopen_excerpt(&store, space, &excerpt, &cancel).unwrap(),
            ReopenedMediaExcerpt::Unavailable(SourceUnavailable::Unverified)
        ));
        assert!(open.playback_input(&store, &cancel).is_err());
        assert_eq!(
            store.media_excerpts(space, open.document_id()).unwrap(),
            [excerpt]
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sparse_multi_gigabyte_source_uses_a_bounded_metadata_witness() {
        let fixture = Fixture::new();
        let name = Path::new("large.mkv");
        let path = fixture.root.join(name);
        let length = 6 * 1024 * 1024 * 1024;
        File::create(&path).unwrap().set_len(length).unwrap();
        let (mut store, space) = fixture.store();
        let cancel = Cancellation::default();
        let open = register_expected_media(
            &mut store,
            space,
            &fixture.root,
            name,
            identity(&path),
            None,
            &cancel,
        )
        .unwrap();
        let version = store.version(open.version()).unwrap().unwrap();
        let expected = fs::metadata(&path).unwrap();
        assert_eq!(&version.fingerprint[..8], VERSION_DOMAIN);
        assert_eq!(
            &version.fingerprint[8..],
            &FileVersion::from(&expected).cache_key_bytes()
        );
        let identity_without_birth = LocalIdentity {
            device: expected.dev(),
            inode: expected.ino(),
            birth_time: None,
        };
        let key = MediaVersion::parse(&version.fingerprint)
            .unwrap()
            .source_key(identity_without_birth);
        let (identity, fallback) = split_media_source_key(&key).unwrap();
        assert_eq!(identity, identity_without_birth.key_bytes());
        assert_eq!(fallback, Some(&version.fingerprint[8..]));
        assert_eq!(
            open.playback_input(&store, &cancel)
                .unwrap()
                .metadata()
                .unwrap()
                .len(),
            length
        );
        cancel.cancel();
        assert!(matches!(
            open.playback_input(&store, &cancel),
            Err(MediaWorkspaceError::Source(LocalSourceError::Cancelled))
        ));
    }
}
