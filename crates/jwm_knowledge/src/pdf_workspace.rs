//! The local collect, read, capture and reopen workflow for PDF. A page is
//! rendered from an authorized descriptor on a worker. The displayed snapshot
//! retains its version and geometry, so capturing it requires no new file read.

#[cfg(feature = "text-index")]
use crate::text_index::{TextHit, TextIndex, TextIndexError};
use crate::{
    anchors::SourceUnavailable,
    local_source::{
        self, Binding, FINGERPRINT_BYTES, LocalIdentity, LocalSourceError, METADATA_BYTES,
        PinnedFile, same_fingerprinted_bytes, source_fingerprint, source_key, split_source_key,
    },
    pdf_anchors::{
        PdfAnchor, PdfAnchorUnavailable, PdfPageSize, PdfPageText, PdfRect, PdfResolution,
        PdfSource, PdfWordBox,
    },
    store::{
        CollectionId, FileObservation, PdfExcerpt, Root, SpaceId, Store, StoreError, VersionId,
    },
};
use jwm_file_core::{Cancellation, FileIdentity};
pub use jwm_pdf::MAX_RENDER_DIMENSION;
use jwm_pdf::{MAX_INPUT_BYTES, PageText, PdfDocument, PdfError, RenderedPage};
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    ops::Range,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_RELOCATION_PAGES: usize = 64;
const MAX_RELOCATION_BYTES: usize = 16 * 1024 * 1024;
const MAX_RELOCATION_TIME: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum PdfWorkspaceError {
    Store(StoreError),
    Source(LocalSourceError),
    Pdf(PdfError),
    #[cfg(feature = "text-index")]
    Index(TextIndexError),
    Unavailable(SourceUnavailable),
    UnsupportedFormat,
    InvalidLayout,
    InvalidSelection,
}

impl fmt::Display for PdfWorkspaceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(out),
            Self::Source(error) => error.fmt(out),
            Self::Pdf(error) => error.fmt(out),
            #[cfg(feature = "text-index")]
            Self::Index(error) => error.fmt(out),
            Self::Unavailable(reason) => out.write_str(match reason {
                SourceUnavailable::Missing => "The PDF source file is missing",
                SourceUnavailable::Offline => "The PDF source root is unavailable",
                SourceUnavailable::Replaced => "The PDF source file or root was replaced",
                SourceUnavailable::IdentityConflict => {
                    "The PDF source conflicts with a Notes identity"
                }
                SourceUnavailable::Unverified => {
                    "The PDF version could not be verified in this space"
                }
            }),
            Self::UnsupportedFormat => out.write_str("Select a PDF document"),
            Self::InvalidLayout => out.write_str("The PDF page layout could not be verified"),
            Self::InvalidSelection => out.write_str("Select text within the displayed PDF page"),
        }
    }
}

impl std::error::Error for PdfWorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Pdf(error) => Some(error),
            #[cfg(feature = "text-index")]
            Self::Index(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LocalSourceError> for PdfWorkspaceError {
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

impl From<StoreError> for PdfWorkspaceError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotesIdConflict => Self::Unavailable(SourceUnavailable::IdentityConflict),
            StoreError::RootNotAuthorized => Self::Unavailable(SourceUnavailable::Unverified),
            StoreError::SourceChanged => Self::Unavailable(SourceUnavailable::Replaced),
            error => Self::Store(error),
        }
    }
}

impl From<PdfError> for PdfWorkspaceError {
    fn from(error: PdfError) -> Self {
        match error {
            PdfError::SourceChanged => Self::Unavailable(SourceUnavailable::Unverified),
            error => Self::Pdf(error),
        }
    }
}

type Result<T> = std::result::Result<T, PdfWorkspaceError>;

/// The verified revision selected for reading. The workspace holds no file
/// descriptors between operations.
#[derive(Clone, Debug)]
pub struct OpenPdf {
    space: SpaceId,
    document_id: String,
    path: PathBuf,
    version: VersionId,
    fingerprint: [u8; FINGERPRINT_BYTES],
    page_count: u32,
}

impl OpenPdf {
    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> VersionId {
        self.version
    }

    pub fn page_count(&self) -> u32 {
        self.page_count
    }
}

/// Text, word boxes and a rendering from the same authorized PDF revision.
#[derive(Debug)]
pub struct OpenPdfPage {
    document: OpenPdf,
    layout: PageLayout,
    rendered: RenderedPage,
}

impl OpenPdfPage {
    pub fn document(&self) -> &OpenPdf {
        &self.document
    }

    pub fn page_number(&self) -> u32 {
        self.layout.page
    }

    pub fn display_label(&self) -> Option<&str> {
        self.layout.display_label.as_deref()
    }

    pub fn text(&self) -> &str {
        &self.layout.text
    }

    pub fn size(&self) -> PdfPageSize {
        self.layout.size
    }

    pub fn words(&self) -> &[PdfWordBox] {
        &self.layout.words
    }

    pub fn rendered(&self) -> &RenderedPage {
        &self.rendered
    }
}

pub struct PdfSelection<'a> {
    pub request_id: &'a str,
    pub range: Range<usize>,
    pub comment: &'a str,
}

#[derive(Debug)]
pub struct ReopenedPdfExcerpt {
    pub resolution: PdfResolution,
    pub document: Option<OpenPdf>,
    pub page: Option<OpenPdfPage>,
}

/// Collects the selected PDF under an already authorized root.
pub fn register_expected_pdf(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: FileIdentity,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenPdf> {
    require_pdf(relative)?;
    let root = store
        .roots(space)?
        .into_iter()
        .find(|saved| saved.path == root)
        .ok_or(PdfWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ))?;
    let pdf = VerifiedPdf::new(
        &root,
        relative,
        Binding::Selection(expected),
        None,
        None,
        cancel,
    )?;
    pdf.register(store, space, collection, cancel)
}

/// Collect a PDF only from the revision verified by the selected search hit.
#[cfg(feature = "text-index")]
pub fn register_indexed_pdf(
    index: &TextIndex,
    store: &mut Store,
    space: SpaceId,
    hit: &TextHit,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenPdf> {
    let relative = hit.relative_path();
    require_pdf(relative)?;
    let source = index
        .confirm(store, space, hit, cancel)
        .map_err(PdfWorkspaceError::Index)?;
    VerifiedPdf::new(
        hit.root(),
        relative,
        Binding::Indexed(source),
        None,
        None,
        cancel,
    )?
    .register(store, space, collection, cancel)
}

/// Opens the current revision of a registered PDF and records its version.
pub fn open_pdf(
    store: &mut Store,
    space: SpaceId,
    document: &str,
    cancel: &Cancellation,
) -> Result<OpenPdf> {
    with_saved(store, space, document, None, cancel, |store, pdf| {
        pdf.publish(store, space, document, cancel)
    })
}

/// Reads the requested one-based page of the exact revision the user opened.
pub fn read_page(
    store: &mut Store,
    opened: &OpenPdf,
    page: u32,
    render_dimension: u32,
    cancel: &Cancellation,
) -> Result<OpenPdfPage> {
    with_saved(
        store,
        opened.space,
        opened.document_id(),
        Some(opened),
        cancel,
        |store, pdf| {
            let layout = pdf.layout(page, &|| cancel.check().is_err())?;
            pdf.open_page(store, opened, layout, render_dimension, cancel)
        },
    )
}

/// Searches the other pages of the displayed revision once, in reading or
/// reverse order, wrapping at the document boundary. The caller has already
/// checked the displayed page. Only the chosen page needs a rendering.
/// A changed revision, cancellation or an unreadable page is not a miss.
pub fn find_other_page<T>(
    store: &mut Store,
    displayed: &OpenPdfPage,
    backwards: bool,
    render_dimension: u32,
    cancel: &Cancellation,
    mut choose: impl FnMut(&str) -> Option<T>,
) -> Result<Option<(OpenPdfPage, T)>> {
    let opened = displayed.document();
    with_saved(
        store,
        opened.space,
        opened.document_id(),
        Some(opened),
        cancel,
        |store, pdf| {
            let cancelled = || cancel.check().is_err();
            let count = opened.page_count();
            let mut page = displayed.page_number();
            for _ in 1..count {
                page = match (backwards, page) {
                    (true, 1) => count,
                    (true, n) => n - 1,
                    (false, n) if n == count => 1,
                    (false, n) => n + 1,
                };
                let layout = pdf.layout(page, &cancelled)?;
                if let Some(hit) = choose(&layout.text) {
                    let page = pdf.open_page(store, opened, layout, render_dimension, cancel)?;
                    return Ok(Some((page, hit)));
                }
            }
            pdf.pinned.verify(cancel)?;
            Ok(None)
        },
    )
}

/// Captures a page-local UTF-8 byte range from the displayed snapshot.
pub fn capture_selection(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenPdfPage,
    selection: PdfSelection<'_>,
) -> Result<PdfExcerpt> {
    if displayed.document.space != space {
        return Err(PdfWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ));
    }
    let anchor = PdfAnchor::capture(&displayed.layout.anchor_page()?, selection.range)
        .ok_or(PdfWorkspaceError::InvalidSelection)?;
    let excerpt = PdfExcerpt {
        id: selection.request_id.to_owned(),
        version: displayed.document.version(),
        anchor,
        comment: selection.comment.to_owned(),
    };
    store.capture_pdf(space, &excerpt)?;
    Ok(excerpt)
}

/// Resolves an excerpt against a verified PDF, drawing the resolved page when
/// there is a single location. The captured anchor remains unchanged.
pub fn reopen_excerpt(
    store: &mut Store,
    space: SpaceId,
    excerpt: &PdfExcerpt,
    render_dimension: u32,
    cancel: &Cancellation,
) -> Result<ReopenedPdfExcerpt> {
    if !excerpt.anchor.is_valid() {
        return Ok(unavailable(PdfAnchorUnavailable::InvalidAnchor));
    }
    let Some(captured) = store.version(excerpt.version)? else {
        return Ok(unavailable(PdfAnchorUnavailable::Source(
            SourceUnavailable::Missing,
        )));
    };
    let result = with_saved(
        store,
        space,
        &captured.document_id,
        None,
        cancel,
        |store, pdf| {
            let cancelled = || cancel.check().is_err();
            let unchanged = captured.fingerprint == pdf.fingerprint
                || (captured.captured_path.strip_prefix(&pdf.root.path).ok() != Some(pdf.relative)
                    && same_fingerprinted_bytes(&pdf.fingerprint, &captured.fingerprint));
            let (resolution, layout) = if unchanged {
                pdf.resolve_exact(&excerpt.anchor, &cancelled)?
            } else {
                pdf.resolve_updated(&excerpt.anchor, &cancelled)?
            };
            let page_data = layout
                .map(|layout| -> Result<_> {
                    let rendered = pdf.rendered(&layout, render_dimension, &cancelled)?;
                    Ok((layout, rendered))
                })
                .transpose()?;
            let document = pdf.publish(store, space, &captured.document_id, cancel)?;
            let page = page_data.map(|(layout, rendered)| OpenPdfPage {
                document: document.clone(),
                layout,
                rendered,
            });
            Ok(ReopenedPdfExcerpt {
                resolution,
                document: Some(document),
                page,
            })
        },
    );
    match result {
        Err(PdfWorkspaceError::Unavailable(reason)) => {
            Ok(unavailable(PdfAnchorUnavailable::Source(reason)))
        }
        Err(PdfWorkspaceError::UnsupportedFormat) => Ok(unavailable(PdfAnchorUnavailable::Source(
            SourceUnavailable::Unverified,
        ))),
        result => result,
    }
}

fn unavailable(reason: PdfAnchorUnavailable) -> ReopenedPdfExcerpt {
    ReopenedPdfExcerpt {
        resolution: PdfResolution::Unavailable(reason),
        document: None,
        page: None,
    }
}

fn with_saved<T>(
    store: &mut Store,
    space: SpaceId,
    document: &str,
    expected: Option<&OpenPdf>,
    cancel: &Cancellation,
    work: impl FnOnce(&mut Store, &VerifiedPdf<'_>) -> Result<T>,
) -> Result<T> {
    let (path, key) =
        store
            .document_binding(space, document)?
            .ok_or(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ))?;
    require_pdf(&path)?;
    if expected.is_some_and(|expected| expected.path() != path) {
        return Err(PdfWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ));
    }
    let root = store
        .roots(space)?
        .into_iter()
        .filter(|root| path.starts_with(&root.path))
        .max_by_key(|root| root.path.components().count())
        .ok_or(PdfWorkspaceError::Unavailable(
            SourceUnavailable::Unverified,
        ))?;
    let relative = path
        .strip_prefix(&root.path)
        .map_err(|_| PdfWorkspaceError::Unavailable(SourceUnavailable::Unverified))?;
    let (identity_key, fallback) = split_source_key(&key).ok_or(PdfWorkspaceError::Unavailable(
        SourceUnavailable::Unverified,
    ))?;
    let fingerprint = expected.map(|expected| expected.fingerprint.as_slice());
    let bound = Binding::Saved {
        identity_key,
        version_key: fallback.or(fingerprint).map(|key| &key[..METADATA_BYTES]),
    };
    let pdf = VerifiedPdf::new(&root, relative, bound, Some(&key), fingerprint, cancel)?;
    work(store, &pdf)
}

fn require_pdf(path: &Path) -> Result<()> {
    path.extension()
        .filter(|extension| extension.eq_ignore_ascii_case("pdf"))
        .map(|_| ())
        .ok_or(PdfWorkspaceError::UnsupportedFormat)
}

struct VerifiedPdf<'a> {
    root: &'a Root,
    relative: &'a Path,
    pinned: PinnedFile<'a>,
    source_key: Vec<u8>,
    fingerprint: [u8; FINGERPRINT_BYTES],
    pdf: PdfDocument,
}

impl<'a> VerifiedPdf<'a> {
    fn new(
        root: &'a Root,
        relative: &'a Path,
        binding: Binding<'_>,
        expected_key: Option<&[u8]>,
        expected_fingerprint: Option<&[u8]>,
        cancel: &Cancellation,
    ) -> Result<Self> {
        let identity = verified_root(root)?;
        let pinned = local_source::pin(
            &root.path,
            identity,
            relative,
            Some(binding),
            MAX_INPUT_BYTES as usize,
            cancel,
        )
        .map_err(|error| {
            if expected_fingerprint.is_some() && matches!(error, LocalSourceError::Changed) {
                PdfWorkspaceError::Unavailable(SourceUnavailable::Unverified)
            } else {
                error.into()
            }
        })?;
        let fingerprint = source_fingerprint(pinned.version(), digest(&pinned, cancel)?);
        let source_key = source_key(pinned.identity(), &fingerprint);
        if expected_key.is_some_and(|expected| expected != source_key)
            || expected_fingerprint.is_some_and(|expected| expected != fingerprint)
        {
            return Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ));
        }
        let pdf = PdfDocument::open(pinned.clone_input().map_err(PdfError::Io)?, &|| {
            cancel.check().is_err()
        })?;
        if pdf.version() != pinned.version() {
            return Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ));
        }
        pinned.verify(cancel)?;
        Ok(Self {
            root,
            relative,
            pinned,
            source_key,
            fingerprint,
            pdf,
        })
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

    fn opened(&self, space: SpaceId, document_id: String, version: VersionId) -> OpenPdf {
        OpenPdf {
            space,
            document_id,
            version,
            path: self.root.path.join(self.relative),
            fingerprint: self.fingerprint,
            page_count: self.pdf.page_count(),
        }
    }

    fn register(
        &self,
        store: &mut Store,
        space: SpaceId,
        collection: Option<CollectionId>,
        cancel: &Cancellation,
    ) -> Result<OpenPdf> {
        self.pinned.verify(cancel)?;
        let (document, version) = match collection {
            Some(collection) => {
                store.register_file_in_collection(space, collection, self.observation())
            }
            None => store.register_file(space, self.observation()),
        }?;
        Ok(self.opened(space, document, version))
    }

    fn publish(
        &self,
        store: &mut Store,
        space: SpaceId,
        document: &str,
        cancel: &Cancellation,
    ) -> Result<OpenPdf> {
        self.pinned.verify(cancel)?;
        let version = store.register_document_version(space, document, self.observation())?;
        self.pinned.verify(cancel)?;
        Ok(self.opened(space, document.to_owned(), version))
    }

    fn open_page(
        &self,
        store: &mut Store,
        opened: &OpenPdf,
        mut layout: PageLayout,
        render_dimension: u32,
        cancel: &Cancellation,
    ) -> Result<OpenPdfPage> {
        let cancelled = || cancel.check().is_err();
        layout.display_label = self.pdf.page_label(layout.page, &cancelled)?;
        let rendered = self.rendered(&layout, render_dimension, &cancelled)?;
        let document = self.publish(store, opened.space, opened.document_id(), cancel)?;
        if document.version() != opened.version() {
            return Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ));
        }
        Ok(OpenPdfPage {
            document,
            layout,
            rendered,
        })
    }

    fn layout(&self, page: u32, cancelled: &impl Fn() -> bool) -> Result<PageLayout> {
        let text = self.pdf.extract_page(page, cancelled)?;
        if text.page != page {
            return Err(PdfWorkspaceError::InvalidLayout);
        }
        PageLayout::new(text)
    }

    fn labeled_layout(&self, page: u32, cancelled: &impl Fn() -> bool) -> Result<PageLayout> {
        let mut layout = self.layout(page, cancelled)?;
        layout.display_label = self.pdf.page_label(page, cancelled)?;
        Ok(layout)
    }

    fn rendered(
        &self,
        page: &PageLayout,
        dimension: u32,
        cancelled: &impl Fn() -> bool,
    ) -> Result<RenderedPage> {
        let rendered = self.pdf.render_page(page.page, dimension, cancelled)?;
        if rendered.page != page.page {
            return Err(PdfWorkspaceError::InvalidLayout);
        }
        Ok(rendered)
    }

    fn resolve_exact(
        &self,
        anchor: &PdfAnchor,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(PdfResolution, Option<PageLayout>)> {
        let Some(page) = anchor
            .page_index()
            .checked_add(1)
            .filter(|page| *page <= self.pdf.page_count())
        else {
            return Ok((
                PdfResolution::Unavailable(PdfAnchorUnavailable::PageMismatch),
                None,
            ));
        };
        let mut layout = self.labeled_layout(page, cancelled)?;
        let resolution = anchor.resolve(PdfSource::Unchanged(&layout.anchor_page()?));
        let selected = if let PdfResolution::Exact(location) = &resolution {
            layout.display_label.clone_from(&location.display_label);
            Some(layout)
        } else {
            None
        };
        Ok((resolution, selected))
    }

    fn resolve_updated(
        &self,
        anchor: &PdfAnchor,
        cancelled: &impl Fn() -> bool,
    ) -> Result<(PdfResolution, Option<PageLayout>)> {
        let count = self.pdf.page_count();
        let first = anchor
            .page_index()
            .checked_add(1)
            .filter(|page| *page <= count);
        let order = first
            .into_iter()
            .chain((1..=count).filter(|page| Some(*page) != first));
        let deadline = Instant::now() + MAX_RELOCATION_TIME;
        let mut pages = Vec::new();
        let mut bytes = 0;
        for page in order.take(MAX_RELOCATION_PAGES) {
            if Instant::now() >= deadline {
                break;
            }
            let layout = self.layout(page, &|| cancelled() || Instant::now() >= deadline);
            let layout = match layout {
                Ok(layout) => layout,
                Err(PdfWorkspaceError::Pdf(PdfError::Cancelled))
                    if !cancelled() && Instant::now() >= deadline =>
                {
                    break;
                }
                Err(PdfWorkspaceError::Pdf(PdfError::Busy)) => break,
                Err(
                    PdfWorkspaceError::Pdf(
                        PdfError::Timeout
                        | PdfError::OutputLimit
                        | PdfError::InvalidWorkerOutput(_),
                    )
                    | PdfWorkspaceError::InvalidLayout,
                ) => continue,
                Err(error) => return Err(error),
            };
            bytes += layout.text.len() + layout.words.len() * size_of::<PdfWordBox>();
            if bytes > MAX_RELOCATION_BYTES {
                break;
            }
            pages.push(layout);
        }
        pages.sort_unstable_by_key(|page| page.page);
        let witnesses = pages
            .iter()
            .map(PageLayout::anchor_page)
            .collect::<Result<Vec<_>>>()?;
        let mut resolution = anchor.resolve(PdfSource::Updated {
            pages: &witnesses,
            page_count: count,
        });
        let selected = if let PdfResolution::Updated(location) = &mut resolution {
            let mut selected = pages
                .into_iter()
                .find(|page| page.page - 1 == location.page_index);
            if let Some(page) = &mut selected {
                page.display_label = self.pdf.page_label(page.page, cancelled)?;
                location.display_label.clone_from(&page.display_label);
            }
            selected
        } else {
            None
        };
        Ok((resolution, selected))
    }
}

fn verified_root(root: &Root) -> Result<LocalIdentity> {
    let identity = local_source::root_identity(&root.path).map_err(|error| match error {
        LocalSourceError::Io(error) if error.kind() == io::ErrorKind::NotFound => {
            PdfWorkspaceError::Unavailable(SourceUnavailable::Offline)
        }
        error => error.into(),
    })?;
    if root.identity != identity.key_bytes() {
        return Err(PdfWorkspaceError::Unavailable(SourceUnavailable::Replaced));
    }
    Ok(identity)
}

fn digest(file: &PinnedFile<'_>, cancel: &Cancellation) -> Result<[u8; 32]> {
    let input = file.clone_input().map_err(PdfError::Io)?;
    let length = file.version().byte_len();
    let mut sha = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut position = 0;
    while position < length {
        cancel.check().map_err(|_| PdfError::Cancelled)?;
        let available = (length - position).min(buffer.len() as u64) as usize;
        let bytes = match input.read_at(&mut buffer[..available], position) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(PdfError::Io(error).into()),
        };
        if bytes == 0 {
            return Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified,
            ));
        }
        sha.update(&buffer[..bytes]);
        position += bytes as u64;
    }
    file.verify(cancel)?;
    Ok(sha.finalize().into())
}

#[derive(Debug)]
struct PageLayout {
    page: u32,
    display_label: Option<String>,
    size: PdfPageSize,
    text: String,
    words: Vec<PdfWordBox>,
}

impl PageLayout {
    fn new(text: PageText) -> Result<Self> {
        let size = PdfPageSize::from_points(text.width_points, text.height_points)
            .ok_or(PdfWorkspaceError::InvalidLayout)?;
        let words = text
            .words
            .into_iter()
            .map(|word| {
                let bounds = word.bounds;
                PdfRect::from_points(bounds.x_min, bounds.y_min, bounds.x_max, bounds.y_max)
                    .map(|bounds| PdfWordBox {
                        range: word.range,
                        bounds,
                    })
                    .ok_or(PdfWorkspaceError::InvalidLayout)
            })
            .collect::<Result<_>>()?;
        let page = Self {
            page: text.page,
            display_label: None,
            size,
            text: text.text,
            words,
        };
        page.anchor_page()?;
        Ok(page)
    }

    fn anchor_page(&self) -> Result<PdfPageText<'_>> {
        let index = self
            .page
            .checked_sub(1)
            .ok_or(PdfWorkspaceError::InvalidLayout)?;
        PdfPageText::new(
            index,
            self.display_label.as_deref(),
            self.size,
            &self.text,
            &self.words,
        )
        .ok_or(PdfWorkspaceError::InvalidLayout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{markdown, text_workspace};
    use std::{fs, io::Write as _};

    const PDF: &[u8] = include_bytes!("../../jwm_pdf/tests/fixtures/layout.pdf");
    const REQUEST: &str = "fedcba98765432100123456789abcdef";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("jwm-pdf-workspace-{}", markdown::new_id().unwrap()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn store(&self) -> Store {
            Store::at(&self.0.join("knowledge")).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "requires the Poppler command-line PDF tools"]
    fn collects_renders_captures_and_reopens_a_verified_pdf() {
        let fixture = Fixture::new();
        let root = fixture.0.join("sources");
        fs::create_dir(&root).unwrap();
        let relative = Path::new("research.PDF");
        let path = root.join(relative);
        fs::write(&path, PDF).unwrap();
        let cancel = Cancellation::default();
        let root_identity = local_source::root_identity(&root).unwrap();
        let identity = local_source::pin(
            &root,
            root_identity,
            relative,
            None,
            MAX_INPUT_BYTES as usize,
            &cancel,
        )
        .unwrap()
        .identity();
        let mut store = fixture.store();
        let space = store.create_space("Research").unwrap();
        let collection = store.create_collection(space, "Evidence").unwrap();
        assert!(matches!(
            register_expected_pdf(
                &mut store,
                space,
                &root,
                relative,
                identity.file_identity(),
                Some(collection),
                &cancel
            ),
            Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified
            ))
        ));
        text_workspace::attach_expected_root(
            &mut store,
            space,
            &root,
            root_identity.file_identity(),
        )
        .unwrap();
        let opened = register_expected_pdf(
            &mut store,
            space,
            &root,
            relative,
            identity.file_identity(),
            Some(collection),
            &cancel,
        )
        .unwrap();
        assert_eq!(opened.page_count(), 3);
        assert_eq!(opened.path(), &path);
        assert_eq!(
            store.documents(space, Some(collection)).unwrap()[0].id,
            opened.document_id()
        );
        let version = store.version(opened.version()).unwrap().unwrap();
        assert_eq!(
            &version.fingerprint[METADATA_BYTES..],
            &Sha256::digest(PDF)[..]
        );
        assert_eq!(
            open_pdf(&mut store, space, opened.document_id(), &cancel)
                .unwrap()
                .version(),
            opened.version()
        );

        let first = read_page(&mut store, &opened, 1, 320, &cancel).unwrap();
        assert_eq!(first.size().points(), (360.0, 270.0));
        assert_eq!(
            (first.rendered().width, first.rendered().height),
            (320, 240)
        );
        assert!(!first.text().contains("Outside the crop"));
        let rotated = read_page(&mut store, &opened, 2, 320, &cancel).unwrap();
        assert_eq!(rotated.size().points(), (180.0, 260.0));
        assert!(rotated.rendered().height > rotated.rendered().width);
        assert!(rotated.text().contains("Rotated evidence"));
        let scanned = read_page(&mut store, &opened, 3, 320, &cancel).unwrap();
        assert!(scanned.text().is_empty());
        assert!(!scanned.rendered().png.is_empty());

        let (found, at) = find_other_page(&mut store, &rotated, false, 320, &cancel, |text| {
            text.find("Café")
        })
        .unwrap()
        .unwrap();
        assert_eq!(found.page_number(), 1);
        assert_eq!(found.document().version(), opened.version());
        assert_eq!(found.text(), first.text());
        assert_eq!(found.words(), first.words());
        assert!(found.text()[at..].starts_with("Café"));
        let mut seen = Vec::new();
        let hit = find_other_page(&mut store, &first, true, 320, &cancel, |text| {
            seen.push(text.to_owned());
            None::<()>
        })
        .unwrap();
        assert!(hit.is_none());
        assert_eq!(seen, [scanned.text(), rotated.text()]);
        let cancelled = Cancellation::default();
        let mut visits = 0;
        let interrupted = find_other_page(&mut store, &first, true, 320, &cancelled, |_| {
            visits += 1;
            cancelled.cancel();
            None::<()>
        });
        assert!(interrupted.is_err());
        assert_eq!(visits, 1);
        assert!(matches!(
            capture_selection(
                &mut store,
                space,
                &scanned,
                PdfSelection {
                    request_id: REQUEST,
                    range: 0..1,
                    comment: ""
                }
            ),
            Err(PdfWorkspaceError::InvalidSelection)
        ));

        let quote = "Café evidence";
        let start = first.text().find(quote).unwrap();
        let selection = || PdfSelection {
            request_id: REQUEST,
            range: start..start + quote.len(),
            comment: "Portable reference",
        };
        let captured = capture_selection(&mut store, space, &first, selection()).unwrap();
        assert_eq!(
            capture_selection(&mut store, space, &first, selection()).unwrap(),
            captured
        );
        assert_eq!(captured.anchor.quote(), quote);
        assert_eq!(captured.anchor.rectangles().len(), 2);
        drop(store);

        let mut store = fixture.store();
        assert_eq!(
            store.pdf_excerpts(space, opened.document_id()).unwrap(),
            std::slice::from_ref(&captured)
        );
        let exact = reopen_excerpt(&mut store, space, &captured, 320, &cancel).unwrap();
        let PdfResolution::Exact(location) = exact.resolution else {
            panic!("expected exact PDF resolution")
        };
        assert_eq!(location.page_index, 0);
        assert_eq!(location.rectangles, captured.anchor.rectangles());
        assert_eq!(exact.page.unwrap().document().version(), opened.version());

        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n% an in-place source edit\n")
            .unwrap();
        assert!(matches!(
            read_page(&mut store, &opened, 1, 320, &cancel),
            Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified
            ))
        ));
        assert!(matches!(
            find_other_page(&mut store, &first, false, 320, &cancel, |_| -> Option<()> {
                panic!("changed PDF must not be searched")
            }),
            Err(PdfWorkspaceError::Unavailable(
                SourceUnavailable::Unverified
            ))
        ));
        let updated = reopen_excerpt(&mut store, space, &captured, 320, &cancel).unwrap();
        if identity.birth_time.is_some() {
            assert!(
                matches!(updated.resolution, PdfResolution::Updated(location) if location.page_index == 0)
            );
            assert_ne!(updated.page.unwrap().document().version(), opened.version());
        } else {
            assert!(matches!(
                updated.resolution,
                PdfResolution::Unavailable(PdfAnchorUnavailable::Source(_))
            ));
            assert!(updated.page.is_none());
        }

        fs::rename(&path, root.join("held.pdf")).unwrap();
        fs::write(&path, PDF).unwrap();
        let replaced = reopen_excerpt(&mut store, space, &captured, 320, &cancel).unwrap();
        assert_eq!(
            replaced.resolution,
            PdfResolution::Unavailable(PdfAnchorUnavailable::Source(SourceUnavailable::Replaced))
        );
        assert!(replaced.page.is_none());
        assert!(replaced.document.is_none());
        store.revoke_root(space, &root).unwrap();
        let revoked = reopen_excerpt(&mut store, space, &captured, 320, &cancel).unwrap();
        assert_eq!(
            revoked.resolution,
            PdfResolution::Unavailable(PdfAnchorUnavailable::Source(SourceUnavailable::Unverified))
        );
        assert_eq!(
            store.pdf_excerpts(space, opened.document_id()).unwrap(),
            [captured]
        );
    }
}
